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
- **fast paths that skip wgpu entirely**: `-d N`, single-monitor bare invocation, and `-r` rectangles that exactly cover one output. capture is a single shm decode; no stitch, no GPU readback.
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

same machine (see [measurements](#measurements) above), same time window. all numbers via hyperfine, 5-10 runs each, wayland-native — no XWayland fallback.

| operation                       | wayshot     | grim default | grim `-l 1` | awrf one-shot | **awrf daemon** |
| ------------------------------- | ----------- | ------------ | ----------- | ------------- | --------------- |
| full-desktop (3×4k stitch)      | 1751 ± 8 ms | 1592 ± 7 ms  | 786 ± 6 ms  | 448 ± 8 ms    | **70 ± 3 ms**   |
| single 4k display (`-o` / `-d`) | 538 ± 25 ms | 400 ± 4 ms   | 233 ± 6 ms  | 74 ± 7 ms     | **63 ± 9 ms**   |

awrf daemon is 22-25× faster than the others on the full-desktop case (11× even against grim's fastest-compression mode), 4-6× faster on the single-display case. one-shot awrf is a more modest 2-3× because the wgpu prewarm has to run cold each invocation.

trade-off: awrf's PNG output is ~1.5-2× larger than the other tools' default. that's the cost of `Fast` deflate. for hotkey screenshots, file size on disk matters less than the time you spent staring at the screen waiting for the file to exist.

tools tested but excluded:

- **flameshot** — its native dbus protocol fails on hyprland; `useGrimAdapter=true` makes it shell out to grim and stack its own wrapper on top (1984 ms full, 750 ms single 4k). that's grim's number plus overhead, not a separate benchmark.
- **gnome-screenshot** — falls back to XWayland outside GNOME, capture fails (Gdk-CRITICAL).
- **spectacle** (KDE) — exits clean but writes no file outside KDE.
- **hyprshot / grimblast / grimshot** — shell wrappers around grim+slurp; same numbers as grim plus shell startup tax.
- **scrot, maim, import** — X11-only; under XWayland they capture an empty root window.
