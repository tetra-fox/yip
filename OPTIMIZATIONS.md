# optimizations

things yip does to keep screenshot latency low.

## allocation

- **glibc mmap threshold raised to 200 MB at daemon startup** so the per-request 96 MB output `Vec` recycles through the sbrk heap instead of mmap+munmap every time. ~80 ms / request (measured 2026-07-02, 171 -> 88 ms on a bare full-desktop request).
- **wgpu staging buffer pool** in `Prewarmed` -- per-tile GPU-readback buffer acquired and returned from a sized pool keyed by exact byte size. ~24 ms / request.
- **clipboard PNG rides mtpng.** the `-c` serve helper encodes with mtpng's parallel fast level instead of a clipboard crate's single-threaded encoder, an order of magnitude less time between the capture and the clipboard actually being served.

## PNG encoding

- **[mtpng fork](https://github.com/tetra-fox/mtpng)** with two opt-in features: `crc32fast` (PCLMULQDQ CRC32, ~10× faster than the default table lookup) and `zlib-rs` (pure-rust DEFLATE, ~2× faster than system zlib, memory-safe).
- **Fast compression level.** screenshots aren't archival. ~15% file-size bump for 3× encode speed before parallelism.
- **256 KB `BufWriter`** on the output sink so mtpng's strip writes don't fan into many small syscalls.
- **streaming PNG path** in one-shot `-o -` mode: tiles render-and-encode into a strip buffer in parallel; no full-rgba allocation.
- **streaming wire format for daemon stdout responses** so the client pipes PNG bytes straight to its stdout fd without ever holding the full payload in memory.

## capture

- **zero-copy dmabuf** on linux. compositor writes pixels into a buffer wgpu imports as a texture; no CPU readback. shm fallback if anything in the chain doesn't cooperate.
- **output-set filtering by region.** `-r "X,Y WxH"` only captures the displays the rect intersects; skips two of three monitors when the region's on one.
- **wgpu-skipping fast paths**: `-d N`, single-monitor bare invocation, region rects that match or fit inside one output (one-shot only). single shm decode plus optional memcpy crop; no stitch, no GPU readback.
- **daemon single-output requests go dmabuf.** with the warmed device already in hand, `-d N` and one-monitor regions capture zerocopy and read back only the selected pixels instead of shm's full-output copy + decode. one-monitor region requests 37-41 ms -> ~15 ms, `-d 0` 51 -> 30 ms.
- **window-mode captures go dmabuf too.** both toplevel protocols (hyprland-native and ext) write the window into a dmabuf the stitch samples directly. a monitor-sized window's capture step drops from ~60 ms (shm copy + full decode) to ~2 ms, leaving only the readback of the window's own pixels.
- **parallel multi-monitor capture.** every output's compositor copy happens concurrently; wall time is `max(per-monitor)`, not `sum`.

## startup

- **daemon listener binds before prewarm.** clients hitting the daemon during its ~50-100 ms startup queue via mpsc instead of seeing "no daemon" and falling back to a cold one-shot.
- **wgpu prewarm + capture backend connect run in parallel.** total daemon startup is `max`, not `sum`.
- **wgpu pipeline cache persisted to disk** at `$XDG_CACHE_HOME/yip/pipeline-cache-*.bin`. stitch and picker pipelines compile once.
- **picker pipeline pre-built** against `Bgra8UnormSrgb` in `Prewarmed`; falls back to a per-session build for exotic surface formats.
- **prewarm only when wgpu will actually be needed** -- the wgpu-skipping fast paths don't start the prewarm thread (NVIDIA's driver atexit cleanup needs it drained, so dangling parallelism is a bad trade).
- **self-pipe signal handler** for SIGINT/SIGTERM, so Rust drops on wgpu `Device`/`Instance` run before libc atexit. without this, NVIDIA's driver cleanup deadlocks on its own worker threads and the daemon hangs on Ctrl-C.

## picker

- **mailbox present mode** with `desired_maximum_frame_latency = 1`. one frame less cursor-to-rect latency on every drag.
- **toplevels enumeration runs parallel** with picker wayland setup. on hyprland that's a unix-socket query we don't pay sequentially.
- **stitch buffer dropped before encode** so the picker overlay tears down the instant selection commits; PNG encode runs against an already-transparent screen.

## measurements

hardware: ryzen 9 5950x, rtx 3090 (nvidia proprietary), 3×3840×2160, hyprland on wayland. timings via hyperfine, fresh daemon per benchmark. measured 2026-07-02 against a working desktop (editor + terminals open). reproduce with `just bench-table` ([bench.sh](./bench.sh)).

| path                                                  | time   |
| ----------------------------------------------------- | ------ |
| bare full-desktop (3×4k stitch)                       | 81 ms  |
| `-d 0` (single 4k, daemon dmabuf)                     | 31 ms  |
| `-R "0,0 3840x2160"` (region equals one full monitor) | 34 ms  |
| `-R "4000,200 800x600"` (partial inside one monitor)  | 15 ms  |
| `-o -` (full desktop, PNG streamed over IPC)          | 100 ms |

one-shot (no daemon) on the same rows: full-desktop 467 ms, single 4k 81 ms, small regions ~65 ms. that's process spin-up plus the shm paths -- a cold start can't afford wgpu init, so the daemon is where the dmabuf numbers live.

## vs other linux screenshot tools

same run, same scene; grim 1.6.0 and wayshot 1.5.0 from nixpkgs.

| operation                                    | wayshot        | grim default    | grim `-l 1`   | yip one-shot  | **yip daemon**    |
| -------------------------------------------- | -------------- | --------------- | ------------- | ------------- | ----------------- |
| full-desktop (3×4k stitch)                   | 2100 ± 19 ms   | 1921 ± 89 ms    | 863 ± 13 ms   | 467 ± 16 ms   | **81 ± 3 ms**     |
| single 4k display (`-o` / `-d`)              | 598 ± 19 ms    | 532 ± 11 ms     | 252 ± 7 ms    | 81 ± 3 ms     | **31 ± 2 ms**     |
| region: tiny (300×200, one monitor)          | 111 ± 8 ms     | 31 ± 1 ms       | 31 ± 1 ms     | 65 ± 2 ms     | **15 ± 1 ms**     |
| region: medium (1920×1080, one monitor)      | 266 ± 32 ms    | 214 ± 5 ms      | 98 ± 2 ms     | 65 ± 2 ms     | **15 ± 1 ms**     |
| region: cross-seam (1600×1080, two monitors) | 230 ± 19 ms    | 156 ± 8 ms      | 113 ± 4 ms    | 377 ± 16 ms   | **20 ± 6 ms**     |

- **daemon region rows sit at 15-20 ms regardless of size**: single-monitor regions take the dmabuf reroute (capture plus a readback of just the selection), cross-seam regions take the output-filtered stitch. **grim and wayshot scale with pixel area and pay ~80-125 ms extra on cross-seam** (CPU crop) -- yip doesn't.
- **yip one-shot loses to grim on small single-monitor rects** (less per-process startup) but daemon beats every tool by 6-26× on full-desktop -- the meaningful comparison for hotkey workflows.
