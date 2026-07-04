# milestones

a retroactive tracker, reconstructed from git history. the early commit messages are terse ("w", "r", "e") so the milestones below are read from the diffs, not the subject lines. dates are commit dates.

the project was born as `tinysnap`, renamed to `awrf` (2026-05-17), then to `yip` (2026-05-20).

| span | commits |
| - | - |
| 2026-05-17 to 2026-07-04 | 96 |

## M0 — first light (2026-05-17)

the `init` commit is not a skeleton. it already lands the full shape of the tool: a request-driven capture layer, a wayland backend split into shm and dmabuf paths, a daemon with a unix-socket transport, and a wgpu picker with its own wgsl shader. 10 commits the first day, most of them README wording.

- **shipped**: gpu capture pipeline, wayland shm + dmabuf capture, daemon + unix transport, picker overlay, region keybinds (drag, ctrl-translate, shift-square, alt-center)
- **evidence**: `9630735` init, `70fe7c2` first real TODO/README pass
- **name**: `tinysnap`

## M1 — the picker becomes real (2026-05-18 to 2026-05-19)

multi-monitor stitching lands and the picker grows a proper render path. `cf1bebd` is the big one: +438 lines in `stitch.rs`, the picker rewritten to composite across displays. `9df633d` factors gpu setup into its own `gpu.rs` and adds the first CI workflow. `6e0da8e` adds `geom.rs` for the picker geometry math and a real cli surface.

- **shipped**: multi-monitor stitch, `gpu.rs` extraction, `geom.rs` picker math, `capture/output.rs` output abstraction, first `.github/workflows/ci.yml`
- **evidence**: `cf1bebd` stitch rewrite (+438), `9df633d` gpu.rs + CI, `6e0da8e` geom.rs + cli
- **name**: `tinysnap`

## M2 — the pipeline, the daemon protocol, and the rename (2026-05-20)

the heaviest single day: 21 commits. the output pipeline (`pipeline.rs`) gets built out to handle file + stdout + clipboard fan-out (`2af10bb`, +276). the daemon server protocol is reworked (`9f9f029`, server.rs churns ~240 lines). `OPTIMIZATIONS.md` appears and `bench.sh` lands (`f25a6e9`). the big `4ef9e0e` commit adds +508 lines to the wayland backend. CI moves to a reusable `setup-nix` composite action (`45946fe`). somewhere in here the project becomes `yip`.

- **shipped**: multi-destination output pipeline, reworked daemon protocol, optimization pass + bench harness, region-filtered capture, CI hardening
- **evidence**: `2af10bb` pipeline (+276), `9f9f029` daemon rework, `f25a6e9` bench.sh, `4ef9e0e` wayland (+508), `45946fe` reusable CI action
- **name**: renamed to `yip`

## M3 — capture-layer refactor (2026-06-13 to 2026-06-14)

two commits, both large, both terse. `2ae56fc` reshapes the whole capture layer (dmabuf, output, wayland mod all rewritten). `01db46f` splits the monolithic `wayland/mod.rs` (down ~768 lines) into `setup.rs`, `dispatch.rs`, and `toplevel.rs` — the module layout the project still uses.

- **shipped**: capture layer rewrite, wayland backend split into setup/dispatch/toplevel modules
- **evidence**: `2ae56fc` capture rewrite, `01db46f` wayland module split (+setup, +dispatch, +toplevel)
- **name**: `yip`

## M4 — wgpu 30, dmabuf everywhere, clipboard that survives exit (2026-07-01 to 2026-07-02)

the messages get descriptive here. dmabuf import migrates to wgpu 30's `texture_from_dmabuf_fd` (`08cf737`), deleting the hand-rolled vulkan import. the clipboard moves into a detached helper so `-c` survives process exit (`a4afcfa`), backed by a patched `wl-clipboard-rs` (`16c82dd`). toplevel and daemon single-output captures both route through dmabuf (`6b4eb99`, `9b32615`). clipboard gets its own module (`a01fa38`).

- **shipped**: wgpu 30 dmabuf import, detached clipboard helper (`-c` outlives exit), dmabuf for toplevels + daemon captures, clipboard module, ansi-aware stderr
- **evidence**: `08cf737` wgpu 30, `a4afcfa` clipboard helper, `16c82dd` wl-clipboard-rs patch, `6b4eb99` toplevel dmabuf
- **name**: `yip`

## M5 — screen recording (2026-07-03)

`yip rec` lands in one dense day: 36 commits. built bottom-up — cli surface + ffmpeg dep first (`96b5836`), then the encoder stack proven with synthetic frames (`88a0a5d`), then the continuous dmabuf capture stream (`8856d06`), then monitor recording to mp4 (`0f2c0e4`). the capture loop invariants get fixed one at a time: import per frame to unfreeze output (`a35019d`), drain-on-overrun paced by wall clock (`ca827d3`), capture at the compositor's rate (`10df6ee`). then region recording (`4514b36`), the transparent recording picker (`791fadf`), and recording chrome — borders, panel, countdown — that never lands in the frames (`51cc847`). window recording follows the picker (`6b5b5cd`), the panel tracks the recorded window across monitors (`df7ee6a`), and compositor introspection goes behind a trait with hyprland as the first impl (`6a3edeb`).

- **shipped**: `yip rec` — H.265 MP4 at locked 60fps, monitor/region/window modes, nvenc/vaapi/x265 encode, recording picker, on-screen chrome kept out of frames, window tracking across monitors, desktop audio behind `--audio`
- **evidence**: `96b5836` cli + ffmpeg, `88a0a5d` encoder stack, `8856d06` capture stream, `0f2c0e4` monitor rec, `10df6ee` compositor-rate capture, `791fadf` recording picker, `51cc847` chrome, `6a3edeb` compositor trait
- **name**: `yip`

## M6 — png-only, one clap grammar, picker magnifier (2026-07-03 to 2026-07-04)

cleanup and polish. the image encoding zoo (jpeg/webp/avif/jxl/qoi) gets ripped out for png-only (`5947011`). the cli collapses to one clap grammar with subcommands all the way down (`118ca09`). the picker gets a live magnifier and a tab-toggled tooltip (`d659d1c`, `dc58302`), then refresh tuning (`5d9cffe`, `b9470dc`).

- **shipped**: png-only image output, unified clap subcommand grammar, live magnifier in the recording picker, tab-toggled tooltip
- **evidence**: `5947011` png-only, `118ca09` one clap grammar, `d659d1c` live magnifier, `b9470dc` magnifier dim fix
- **name**: `yip`

---

## where it stands

the tool captures (screenshot + recording) on wayland today, with the picker, daemon, multi-monitor stitch, and dmabuf zero-copy path all in place. the cross-platform seams exist — capture and windowing sit behind traits, daemon IPC behind a swappable transport — but the windows backends are unwritten. the seam razor on `capture_toplevel` is documented with expiry conditions (`130a14f`, `6ff0a64`).

next surfaces, from TODO/README: windows backends, and whatever the compositor-introspection trait grows to cover beyond hyprland.
