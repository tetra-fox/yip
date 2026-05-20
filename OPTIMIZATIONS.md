# optimizations

things awrf does to keep screenshot latency low. ordered roughly by which path each one helps most.

## allocation

- **glibc mmap threshold raised to 200 MB at daemon startup.** the per-request 96 MB output `Vec` recycles through the sbrk heap instead of mmap+munmap every time. ~70 ms / request, because the next-request mmap's page-fault cost goes away too.
- **wgpu staging buffer pool** in `Prewarmed`. per-tile GPU-readback buffer is acquired and returned from a sized pool keyed by exact byte size. ~24 ms / request.
- **arboard clipboard pre-warmed at daemon startup.** the wayland clipboard probe (10-50 ms) happens once, not per `-c` request.

## PNG encoding

- **[mtpng](https://github.com/tetra-fox/mtpng) (our fork)** with two opt-in features:
  - `crc32fast` for the per-chunk CRC32. PCLMULQDQ on x86, ~10× faster than the table lookup mtpng ships with by default.
  - `zlib-rs` for DEFLATE. pure-rust port of zlib, ~2× faster than the system C zlib, and memory-safe.
  - both keep the upstream defaults intact when not opted into, so the fork stays a strict superset.
- **Fast compression level.** screenshots aren't archival. ~15% file-size bump for 3× encode speed before parallelism.
- **256 KB `BufWriter`** on the output sink so mtpng's strip writes don't fan into many small syscalls.
- **streaming PNG path** in one-shot `-o -` mode: tiles render-and-encode into a strip buffer in parallel; no full-rgba allocation.
- **streaming wire format for daemon stdout responses** so the client streams PNG bytes straight to its stdout fd without ever materializing the full payload as a `Vec`.

## capture

- **zero-copy dmabuf** on linux. the compositor writes pixels into a buffer that wgpu imports as a texture; no CPU readback for capture. shm fallback if anything in the chain doesn't cooperate.
- **output-set filtering by region.** `-r X,Y,W,H` only captures the displays the rect intersects. skips two out of three monitors when the region's on one.
- **fast paths that skip wgpu entirely**: `-d N`, single-monitor bare invocation, `-r` rectangles that exactly cover one output, and `-r` rectangles fully inside one output (one-shot only). capture is a single shm decode plus optional CPU memcpy crop; no stitch, no GPU readback. the partial-region case is one-shot-only because the daemon's warmed dmabuf+GPU path is faster than shm+CPU-crop when the device is already initialized (17 ms vs 42 ms measured on a 300×200 region).
- **parallel multi-monitor capture.** every output's compositor copy happens concurrently; wall time is `max(per-monitor)` instead of `sum`.

## startup

- **daemon listener binds before prewarm.** clients that hit the daemon during its ~50-100 ms startup queue via mpsc instead of seeing "no daemon" and falling back to a cold one-shot.
- **wgpu prewarm + capture backend connect + arboard init run in parallel.** three slow startups concurrent; total daemon startup is `max` not `sum`.
- **wgpu pipeline cache persisted to disk** at `$XDG_CACHE_HOME/awrf/pipeline-cache-*.bin`. stitch and picker pipelines compile once and reload on next start.
- **picker pipeline pre-built** against the canonical `Bgra8UnormSrgb` surface format in `Prewarmed`; falls back to a per-session build for exotic compositor formats.
- **prewarm only when wgpu will actually be needed.** the wgpu-skipping fast paths don't even start the prewarm thread (would-be parallelism is a bad trade against the cost of joining the thread when NVIDIA's driver atexit cleanup needs it drained).

## picker

- **mailbox present mode** with `desired_maximum_frame_latency = 1`. one frame less cursor-to-rect latency on every drag.
- **toplevels enumeration runs parallel** with picker wayland setup. on hyprland that's a unix-socket query we don't pay sequentially.
- **stitch buffer dropped before encode.** picker overlay tears down the instant selection is committed; the PNG encode runs against an already-transparent screen so nothing waits on the picker.

## shutdown

- **self-pipe signal handler** for SIGINT/SIGTERM. routes through the main loop so Rust drops on wgpu `Device`/`Instance` run before libc atexit. without this, NVIDIA's driver cleanup deadlocks against its own worker threads and the daemon hangs forever on Ctrl-C.

## measurements

hardware: ryzen 9 5950x (16c/32t), rtx 3090 (nvidia proprietary driver), 3×dell p2415q at 3840×2160 each, hyprland on wayland. all timings via hyperfine, fresh daemon per benchmark.

| path                                                | time  |
| --------------------------------------------------- | ----- |
| bare full-desktop (3×4k stitch)                     | 67 ms |
| `-d 0` (single 4k, shm fast path)                   | 63 ms |
| `-r 0,0,3840,2160` (region equals one full monitor) | 67 ms |
| `-r 4000,200,800,600` (partial inside one monitor)  | 16 ms |
| `-o -` (full desktop, PNG streamed over IPC)        | 83 ms |

three-monitor bare daemon went from ~210 ms to ~67 ms across the optimization audit pass. the remaining time is mostly the GPU→CPU readback (~30 ms of memcpy across PCIe at ~3 GB/s/thread) and DEFLATE on the parallel mtpng workers.

## vs other linux screenshot tools

same machine (see [measurements](#measurements) above), same time window. all numbers via hyperfine, 5-10 runs each, wayland-native, no XWayland fallback.

every number is full capture → PNG encode → bytes written to disk (or to stdout, then flushed). hyperfine's wall-clock runs until the tool exits, and every tool exits after the file is closed. for awrf daemon, the client returns to hyperfine after the daemon sends its `Response`, which it sends after `write_outputs` returns, which only returns after the `BufWriter` over `File` is dropped and flushed. so the daemon's 17 ms is "file exists on disk," not "capture ready in memory."

grim's `-g` and wayshot's `-g` take logical-coord rects; awrf's `-r` takes physical-pixel rects at max-scale; same physical area in each row, expressed in each tool's syntax. wayshot column uses git `main` (literal-geometry-string support is post-1.4.6, unreleased as of bench date); the four cases that hit wayshot's post-screenshot exit hang on NVIDIA are timed via a kill-after-file-stable harness so the hang doesn't pollute the number.

| operation                                    | wayshot      | grim default | grim `-l 1` | awrf one-shot | **awrf daemon** |
| -------------------------------------------- | ------------ | ------------ | ----------- | ------------- | --------------- |
| full-desktop (3×4k stitch)                   | 1724 ± 10 ms | 1592 ± 7 ms  | 786 ± 6 ms  | 445 ± 14 ms   | **70 ± 3 ms**   |
| single 4k display (`-o` / `-d`)              | 468 ± 17 ms  | 400 ± 4 ms   | 233 ± 6 ms  | 68 ± 6 ms     | **53 ± 6 ms**   |
| region: tiny (300×200, one monitor)          | 120 ± 5 ms   | 42 ± 8 ms    | 45 ± 7 ms   | 52 ± 2 ms     | **17 ± 0 ms**   |
| region: medium (1920×1080, one monitor)      | 183 ± 4 ms   | 100 ± 2 ms   | 84 ± 2 ms   | 64 ± 2 ms     | **17 ± 2 ms**   |
| region: cross-seam (1600×1080, two monitors) | 269 ± 11 ms  | 183 ± 3 ms   | 116 ± 6 ms  | 317 ± 6 ms    | **17 ± 1 ms**   |

a few things stand out:

- **awrf daemon stays flat at ~17 ms across all three region cases**, regardless of region size or whether it crosses a monitor seam. that's the region-aware output filter (only captures intersecting outputs) plus parallel multi-monitor capture.
- **grim and wayshot both scale with pixel area and pay ~80-90 ms extra when the region crosses a seam** — they capture both monitors then crop on CPU. awrf doesn't pay that penalty.
- **awrf one-shot is competitive with grim on single-monitor regions** (52 ms tiny / 64 ms medium vs grim's 42-100 ms) because the partial-region case takes the shm fast path — same shape as grim's approach, no wgpu cold-start. cross-seam still pays the ~317 ms wgpu init tax because a true stitch is required and there's no way around the device init.
- on the full-desktop case awrf daemon beats grim default by ~22× and wayshot main by ~25× (11× even against grim's fastest-compression mode), and beats one-shot awrf by ~6× too — daemon mode is the meaningful comparison for hotkey workflows.

trade-off: awrf's PNG output is larger than the other tools' default because of `Fast` deflate. the Truecolor (RGB) encoding on the buffered path closes most of the gap — single-monitor and small-region screenshots come out roughly on par with grim's default-compression file sizes. full-desktop stitches still bear the `Fast` cost because that path streams through `gpu_stitch_to_png` and stays on TruecolorAlpha (see the PNG-encoding section for why). pass `-l default` or `-l high` if you'd rather have smaller files at ~+10 ms or ~+55 ms encode cost respectively.

tools tested but excluded:

- **flameshot** — its native dbus protocol fails on hyprland; `useGrimAdapter=true` makes it shell out to grim and stack its own wrapper on top (1984 ms full, 750 ms single 4k). that's grim's number plus overhead, not a separate benchmark.
- **gnome-screenshot** — falls back to XWayland outside GNOME, capture fails (Gdk-CRITICAL).
- **spectacle** (KDE) — exits clean but writes no file outside KDE.
- **hyprshot / grimblast / grimshot** — shell wrappers around grim+slurp; same numbers as grim plus shell startup tax.
- **scrot, maim, import** — X11-only; under XWayland they capture an empty root window.
