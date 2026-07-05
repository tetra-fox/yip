# release build handoff (scratch, delete once green)

picking this up on a linux/wsl box with nix. the windows session that wrote it
can't run nix, so the static-ffmpeg build is unvalidated. goal: make
`nix build .#yip` produce a portable, full-recording linux binary.

## the one command

```
nix build .#yip -L
```

paste the output back. my bet is it trips on the `withNvcodec` override arg
name (eval error) or the static `.pc` link (undefined x265 symbols). both are
expected first-round failures, see "likely failures" below.

## what the goal binary is

- gnu (not musl): yip is wgpu(vulkan) + wayland, it must dlopen system
  libvulkan/libwayland at runtime, which fully-static musl can't do.
- ffmpeg statically linked in, so no "install ffmpeg" ask. only the encoders
  the recording path names get compiled: libx265 (software hevc) + nvenc.
  vaapi is deferred (see below).
- ELF interpreter patched to `/lib64/ld-linux-x86-64.so.2` and nix RUNPATH
  stripped, so it runs off a normal distro. accepts nixpkgs' recent glibc
  floor. `packages.yip` is the only build; the dev shell stays on plain
  dynamic ffmpeg so `nix develop` doesn't compile ffmpeg from source.

## files changed this session

- `flake.nix` — `ffmpegStatic` helper; `packages.yip` uses it; dropped the
  musl rust-std from the dev-shell toolchain; dev shell `inputsFrom` a
  plain-ffmpeg `callPackage ./package.nix {}`.
- `package.nix` — always static (`buildFeatures = ["ffmpeg-static"]`) +
  `postFixup` patchelf (interpreter reset + `--remove-rpath`).
- `Cargo.toml` — `ffmpeg-static = ["rec", "ffmpeg-the-third/static"]`.
- `justfile`, `.github/workflows/ci.yml` — `check-musl` removed.
- `.github/workflows/build.yml` — reusable (`workflow_call`) + push-to-main
  smoke test, linux-only, `nix build .#yip`.
- `.github/workflows/release.yml` — tag-triggered, calls build.yml, draft
  release of `yip-*`.

## verify after a successful build

```
patchelf --print-interpreter result/bin/yip   # want /lib64/ld-linux-x86-64.so.2
patchelf --print-needed result/bin/yip         # NO libavcodec/libx265/libva.
                                                # ok: libc, libwayland-client,
                                                # libxkbcommon, libgbm, libdrm,
                                                # libstdc++, libgcc_s, libm
result/bin/yip -o /tmp/t.png                    # screenshot path
result/bin/yip rec -o /tmp/t.mp4                # software x265 (check real rec syntax)
result/bin/yip rec --audio -o /tmp/a.mp4        # pipewire capture + aac
```

real portability proof: scp `result/bin/yip` to a non-nix box and run it.

## likely failures and next step

1. **eval error: `function called with unexpected argument 'withNvcodec'`**
   the nixpkgs ffmpeg override arg is named differently in the pinned nixpkgs.
   check the real args:
   ```
   nix eval --json nixpkgs#ffmpeg.override.__functionArgs | tr ',' '\n' | grep -i nv
   ```
   fix: use the right name (maybe `withNvenc`/`withNvcodec`/implied by cuda) or
   drop the line if nvenc is default-on for linux. `withX265`/`withVaapi`
   should be correct; verify the same way if either errors.

2. **link error: undefined reference to `x265_*` (or other codec symbols) at
   the yip link step.** the static ffmpeg's `.pc` `Libs.private` isn't pulling
   the static codec archives. the sys crate (build.rs:748) does
   `pkg_config.statik(true)` and relies ENTIRELY on `.pc --static` output;
   nothing is hardcoded. diagnose inside a shell with the static ffmpeg:
   ```
   pkg-config --static --libs libavcodec   # should list -lx265 etc.
   ```
   fixes to try, in order: add `"--disable-shared"` to the `ffmpegStatic`
   configureFlags so pkg-config can only resolve the `.a`; confirm `pkgs.x265`
   provides a static lib on the search path; set `PKG_CONFIG_ALL_STATIC = "1"`
   in the buildRustPackage `env`.

3. **`.a` not produced / wrong output.** `--enable-static` should emit
   `libav*.a`. confirm they land in the ffmpeg output pkg-config points at
   (`nix build nixpkgs#... ` then `find` the store path, or inspect
   `ffmpegStatic`'s `.dev`/`lib`). if not, `dontDisableStatic` may need
   company (`dontStrip` isn't it; the issue is nixpkgs' `--disable-static`
   default being appended after ours — configure flags are last-wins, so ours
   should already win, but verify with `-L` build logs).

## deferred / open

- **vaapi (iteration 2):** currently `withVaapi = false`. enabling it adds a
  hard `NEEDED libva.so`, so a box without vaapi wouldn't start the binary.
  to add intel/amd hw hevc: enable vaapi AND static-link libva (+libdrm) so
  there's no NEEDED. h265 recording works without this (software + nvenc).
- **windows** is out of the release until it can record with audio: audio
  capture is unimplemented off linux (`src/rec/audio/mod.rs`, pipewire is
  linux-only) and there's no windows ffmpeg toolchain. rejoins after a WASAPI
  backend + vcpkg static ffmpeg. separate feature task.
- **artifact action versions:** `upload-/download-artifact@v4`, `checkout@v6`.
  confirm or repin.

## reference (verified from source)

- recording ffmpeg surface (`src/rec/encoder.rs`): video encoders
  `hevc_vaapi` / `hevc_nvenc` / `libx265`; audio native `aac` behind `--audio`;
  muxer `mp4`/`mov` (movenc) incl fragmented mp4 for stdout; libs avcodec,
  avformat, swscale, avutil (NOT swresample/avfilter/avdevice).
- static trigger: `ffmpeg-the-third/static` -> `CARGO_FEATURE_STATIC` ->
  `pkg_config.statik(true)`. do NOT enable `build`/`build-*` (compiles ffmpeg
  from source) or set `FFMPEG_DIR` (bypasses pkg-config's `--static` transitive
  deps). bindgen/libclang needed always, covered by `rustPlatform.bindgenHook`.
