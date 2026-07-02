# yip follow-ups

Deferred work with concrete trigger conditions. Not a wishlist.

---

## Interactive TUI toplevel picker (`--choose-toplevel`)

**Trigger:** if the native + matched ext-protocol paths still leave
a non-trivial percentage of window-mode captures falling back to
crop. Modeled after `wayshot --choose-toplevel`
([wayshot/src/screenshot.rs:115](https://github.com/waycrate/wayshot/blob/main/wayshot/src/screenshot.rs#L115)).

**Why:** a TUI fuzzy-select over `ext-foreign-toplevel-list-v1`
bypasses the geometry-to-identifier mapping entirely - the user
picks from a list of `"app_id title"` lines and the wayland handle
is known directly. Doesn't help the point-and-click flow but is a
clean fallback for cases where matching can't disambiguate (and
for headless / scripted use).

**Scope:**

- New flag `--choose-toplevel` parallel to `--choose-output` (also
  TBD). Mutually exclusive with `-r` / `-R` / `-d`.
- TUI = `dialoguer::FuzzySelect`. Reads from the existing
  `Capturer::enumerate_toplevels` snapshot, no new capture
  machinery.
- Output via the same `Capturer::capture_toplevel(identifier)`
  path that the visual picker already uses, so 90% of the code is
  reused.

**Out of scope:** integrating the TUI into the visual picker as a
disambiguation fallback. Cool idea but probably more UX harm than
help (modal switch mid-pick).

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

**Impact:** [src/capture/dmabuf.rs](src/capture/dmabuf.rs) ~650 -> ~300 lines.
Unsafe footprint shrinks to the driver modifier query (wgpu doesn't expose
`vkGetPhysicalDeviceFormatProperties2`).

**Concrete deletions:**

- [src/capture/dmabuf.rs](src/capture/dmabuf.rs)
  `try_open_device_with_dmabuf_modifier` - gone. Replace with
  `required_features: wgt::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF` in the
  `DeviceDescriptor` and let wgpu handle extension wiring.
- [src/capture/dmabuf.rs](src/capture/dmabuf.rs) `import_to_wgpu` body -
  replace ~150 lines with one `texture_from_dmabuf_fd` call wrapped by
  `as_hal` / `create_texture_from_hal`.
- [src/capture/dmabuf.rs](src/capture/dmabuf.rs) `formats_for` - drop the
  `vk::Format` half; only need the wgpu format mapping.
- The drop_callback dance for freeing `VkDeviceMemory` - gone, wgpu-hal
  manages it.

**What stays our problem:**

- gbm allocation half (~120 lines). Out of scope for wgpu by design.
- `driver_supported_modifiers` (~30 lines unsafe). Could be done via
  `vkGetPhysicalDeviceFormatProperties2`; wgpu doesn't wrap it.
- linux-dmabuf-v1 protocol bits in
  [src/capture/wayland/dmabuf.rs](src/capture/wayland/dmabuf.rs).
- gbm BO keepalive lifetime.
- Modifier negotiation between compositor + driver.

**Risk:** wgpu 30 will likely have unrelated breaking changes (winit
bumps, raw-window-handle, surface API tweaks). Budget time for those, not
just the dmabuf swap.

**Validation:** `./target/release/yip -vv -o /tmp/snap.png` should still
log a sub-10ms `dmabuf capture` line on the 3× 4K Hyprland setup.

---

## Route daemon single-output captures through dmabuf

**Trigger:** the next daemon-latency pass, or opportunistically while the
wgpu 30 migration (above) is touching the same code.

**Why:** `plan::plan` emits `CapturePlan::SingleOutput` for `-d N`,
bare-single-monitor, and regions inside one output; the pipeline serves
every such plan with `OutputDelivery::Cpu` (shm), even for daemon requests
that arrive with a warmed wgpu device. shm makes the compositor read the
full output back to CPU and yip decode all of it before cropping. A warmed
dmabuf capture plus a GPU readback of only the selected pixels should beat
that on both counts. Comments in plan.rs (`needs_wgpu`) and pipeline.rs
(the `SingleOutput` arm) used to claim this reroute already existed; they
were corrected 2026-07-01 to describe the actual all-shm behavior.

**Shape:** keep the planner pure. The `SingleOutput` arm in
[src/pipeline.rs](src/pipeline.rs) checks `warmed.is_some()`; when warm,
route through `capture_for_stitch` + `create_stitch` + `sink.stitch` with
the output's logical rect (or `cli.region` via `region_corners` for the
cropped case) instead of `produce_single_display`.

**Validation:** `just bench-table`. The daemon region rows (~15 ms) and
the `-d 0` row (~54 ms) should drop; if they don't, shm stays and this
entry closes as measured-no-win.

---

## Let the daemon own clipboard contents past `yip -c`'s exit

**Trigger:** when the wl-clip-persist dependency feels worth shedding,
or when a user reports clipboard data dying despite `wl-clip-persist`
not running. Today we lean on a separately-installed wl-clip-persist
daemon to re-offer clipboard contents after the original owner dies;
self-contained screenshot-to-clipboard would be nicer.

**Why this isn't a one-line fix (verified empirically 2026-05-18):**
arboard's default wayland write spawns a detached wl-clipboard-rs thread
inside the calling process. That thread serves clipboard requests until
either (a) the process exits, (b) the data source receives
`Event::Cancelled`, or (c) `io::copy` to a requester's pipe fails.

For long-lived processes with **text** data, the thread persists fine
for the process's lifetime, confirmed via a 30-second standalone test.
For **image** data inside the yip daemon, persistence is fragile:
common `wl-paste --type image/png --watch` consumers (clipse,
similar history managers) read the 5.4 MB PNG, close the pipe early,
and `io::copy` errors out. arboard's thread then destroys its data
source and the clipboard appears empty within milliseconds of the set
([wl-clipboard-rs copy.rs:299-349](https://github.com/YaLTeR/wl-clipboard-rs/blob/master/src/copy.rs#L299-L349)).
Net result: even with a long-lived daemon, the detached-thread model
doesn't actually persist images on a typical user setup.

**What would work:** the pattern arboard's
[`examples/daemonize.rs`](https://github.com/1Password/arboard/blob/master/examples/daemonize.rs)
uses: fork+exec a separate child process per clipboard set that
blocks in `Clipboard::new()?.set().wait().image(...)` until another app
overwrites. Each set spawns a fresh child; the child outlives both the
daemon request and the dispatching `yip` client. The child probably
wants to be a hidden `yip clipboard-serve` subcommand the daemon
execs, so the binary set stays one file.

**Open: fork+exec semantics under the multi-threaded daemon.** Plain
`fork()` from a process with rayon, calloop, wayland-client threads is
unsafe (mutexes in undefined state across the fork). `std::process::Command::spawn`
is fork+exec under the hood, which is safe. Use that, not raw fork.

**Files involved:** [src/daemon/server.rs](src/daemon/server.rs) (DaemonApp
owns the spawn dispatch), [src/image.rs](src/image.rs) (the existing
`set_clipboard_image` + `copy_to_clipboard` helpers stay for the
in-process path), new hidden subcommand for the serving child.

**Pre-warm is already done.** [src/daemon/server.rs](src/daemon/server.rs)
holds `clipboard: Option<arboard::Clipboard>` and reuses it across
requests, saving ~10-50 ms per `-c` request. The daemon-owned-clipboard
work above replaces that path, not extends it.

---

## User config file (`yip.toml`)

**Trigger:** any time. Foundation for the global-hotkey TODO below,
which depends on a config file existing to read its `[hotkeys]` table
from. The defaults half is independently useful.

**Why:** today every yip invocation re-specifies its preferences via
flags. A user who always wants `--include-cursor` and `-l default` and
their captures landing in `~/Pictures/yip/%Y/%m%d-%H%M%S.png` has to
either type those each time, alias the binary, or wrap it in a shell
function. A config file is the conventional answer and Windows users
will expect one (no `.zshrc` to stash aliases in).

Design was walked end-to-end via /grill-me; the below is the resolved
plan.

### Location

Single canonical path via the [`directories`](https://docs.rs/directories)
crate's `ProjectDirs::config_dir()`. No search chain, no per-host
fallback.

- Linux: `$XDG_CONFIG_HOME/yip/yip.toml` (defaults to `~/.config/yip/yip.toml`)
- Windows: `%APPDATA%\yip\yip.toml`
- macOS: `~/Library/Application Support/yip/yip.toml` (if/when a
  macOS backend exists)

The `--config PATH` flag **replaces** the default lookup entirely;
it does not layer on top of the default file. `--config /dev/null`
(or any empty file) is the escape hatch for "I want to test with no
config." Missing default path = silent, built-in defaults apply.
Missing `--config PATH` target = hard error (user stated explicit
intent).

### Schema

Two top-level sections, both optional.

```toml
[defaults]
compression = "fast"
quality = 90
include_cursor = true
encoding = "png"
output = ["~/Pictures/yip/%Y%m%d-%H%M%S.png", "@clipboard"]

[hotkeys]
"Ctrl+Shift+3" = "-D -c"
"Ctrl+Shift+4" = "-I -c"
"Ctrl+Shift+5" = "-r '0,0 1920x1080' -o ~/snap.png"
```

`[defaults]` is an **allowlist** of state-of-the-tool flags only:
`compression`, `quality`, `encoding`, `include_cursor`, `clipboard`,
`output` (the destination list, see below). Per-invocation intent
flags (`-r`/`-R`/`-i`/`-I`/`-D`/`-d`, `--list-displays`, `--completions`,
`--version`, `--verbose`) are **not** defaultable; putting them in
`[defaults]` is a config error. Verbose may move into the allowlist
later but punt for v1.

Serde shape: `struct Config { defaults: Defaults, hotkeys: HashMap<String, String> }`
with `#[serde(deny_unknown_fields)]` on `Defaults` so typos like
`quailty = 85` surface as errors instead of silently doing nothing.
The same attribute goes on the `Destination` table struct (see below),
so a typo inside a `[[defaults.output]]` entry errors the same way
rather than being dropped.

### Layered defaults (single source of truth)

The built-in defaults live in the `Defaults` struct itself via
`#[serde(default = "...")]` on every field (or a `Default` impl
matching the schema). When the user file is missing a field, serde
fills it from those defaults automatically. Missing the whole user
file = same as an empty user file, every field falls through.

One source of truth: the `default_*()` functions on `Defaults`. No
separate `default_config.toml` shipped in `src/`, no in-binary const
string, no two-pass merge logic. The "user writes three lines and
gets the rest" UX comes for free from serde's deserialization rules.

No autowrite on first run. If we ever stamp a config file with the
v0.5 defaults the moment a user first runs yip, then bump the
default `compression` value in v0.7, that user is frozen at v0.5
defaults without realizing - they're not actively choosing the old
value, their file just snapshotted it. The empty-file state is
the right "no config" state; the user adds fields when they want to
override.

The discoverability gap (user can't see the defaults without reading
source) is closed by the `yip config defaults` subcommand below,
which serializes the current `Defaults` to TOML on stdout. To seed
a config file from defaults: `yip config defaults > "$(yip config path)"`.
Explicit user action, no surprise, version-stamps the file at the
moment the user chose to do so.

### Destinations (`output` + CLI flags)

The point of multiple destinations is multiple _formats_ from one
capture - png to archive, webp for the web - not the same image written
twice. So encoding (and the quality / compression that go with it) is
**per-destination**, not a single global scalar. A single global scalar
was a simplification that only held while there was one output.

`output` is a list of destinations applied when no destination flag
appears on the CLI. Each entry is a file path, a sigil, or a table:

- `"~/Pictures/yip/%Y%m%d-%H%M%S.png"` - file (strftime + tilde
  expanded), encoding inferred from the extension
- `"-"` - stdout (same sentinel `-o -` uses today)
- `"@clipboard"` - clipboard (sigil prefix so a file named "clipboard"
  is still reachable as `./clipboard`)
- a table, when a destination needs its own encoding / quality /
  compression. The string-list form in the schema example above stays
  valid; the array-of-tables form is what you reach for when one
  destination wants different knobs:

```toml
[[defaults.output]]
path = "~/archive/%Y%m%d.png"
compression = "high"

[[defaults.output]]
path = "~/web/shot.webp"
quality = 70
```

#### One struct, one validator

Both surfaces converge on one internal type. The single source of truth
is that struct plus its validation, not a shared string parser - the CLI
doesn't parse an inline string (see below):

```rust
struct Destination {
    sink: Sink,                   // File(PathBuf) | Stdout | Clipboard
    encoding: Option<Encoding>,   // None -> infer from extension, else global default
    quality: Option<u8>,
    compression: Option<Compression>,
}
```

Config builds `Destination`s from TOML (string entries -> sink with
everything inferred; table entries -> explicit fields). The CLI builds
them from its flags. `effective_encoding` / `effective_quality`, today
methods on `Cli` in [src/cli.rs](src/cli.rs), move onto per-`Destination`
resolution; extension inference (`Encoding::from_extension`) stays.

Effective value per knob, highest priority first: per-destination
override, then the global CLI flag, then the `[defaults]` scalar, then
the built-in default.

#### CLI: positional-scoped flags

`-o` and `-c` become **anchors**, and `-o` / `-q` / `-l` / `-e` all
become repeatable (clap `Append`). A `-q` / `-l` / `-e` binds to the
anchor it follows:

- before the first anchor it sets the invocation-wide default (replaces
  the `[defaults]` scalar for this run): `yip -q 90 -o a.jpeg -o b.jpeg`
  -> both quality 90
- after an anchor it scopes to that destination only:
  `yip -o a.png -l high -o b.webp -q 70` -> a is high-compression png,
  b is quality-70 webp

The rule, stated for users: a flag modifies the destination it follows;
put it before the first `-o`/`-c` to make it global. The footgun this
creates is worth documenting - `yip -o a.png -o b.png -q 90` puts
quality 90 on `b.png` only, because the flag follows `b`.

Implementation: keep `#[derive(Parser)]`, parse through `ArgMatches`
(`Cli::command().get_matches()` then `from_arg_matches`), then one merge
pass with `ArgMatches::indices_of` - each modifier occurrence binds to
the anchor with the greatest argv index below its own; occurrences
before the first anchor are global. No hand-rolled argv walk.

#### Validation: global tolerates, scoped errors

`-q` is meaningful for lossy encoders (jpeg/webp/avif/jxl) and ignored
by the lossless ones (png/pnm/qoi); `-l` is png compression. Today a
global `-q` on a png output is silently skipped
([src/cli.rs:208-213](src/cli.rs#L208-L213)), which is right for a global
flag - "use it where it applies." A _scoped_ `-q` is the user
deliberately attaching quality to one destination, so `-q` scoped to a
png (or `-l` scoped to a jpeg, or any format knob scoped to `@clipboard`,
which has no file format - arboard serves raw RGBA) is a hard error, not
a silent skip. Global = tolerate-and-skip, scoped = reject.

#### List replacement and the empty case

Any destination flag on the CLI (`-o`, `-c`, or piped/redirected stdout)
replaces the entire config `output` list rather than appending -
otherwise "I asked for one file but also got my four configured
destinations." Bare `yip` with no destination flag, no config list, and
no pipe is an error, same as today.

#### IPC wire change

`Cli` is `Serialize`/`Deserialize` and is the payload the one-shot sends
the daemon, so `output: Option<PathBuf>` becoming
`output: Vec<Destination>` (with `Destination` deriving the same) changes
the protocol. Pre-1.0 that is acceptable, but it is a client/daemon
version-skew break - the same class the `picker_space`
`#[serde(default)]` tolerance at [src/cli.rs:257-259](src/cli.rs#L257-L259)
already handles.

### Hotkey values

Each `[hotkeys]` entry maps an accelerator string to a yip-argv
string. The accelerator is whatever
[`global_hotkey::hotkey::HotKey::from_str`](https://docs.rs/global-hotkey)
parses - the Electron / Tauri accelerator format:

- `+`-separated, modifiers `Ctrl` / `Shift` / `Alt` / `Super` plus
  the portable `CmdOrCtrl` alias
- Key names from the W3C `UIEvents-Code` spec: `KeyA`, `Digit4`,
  `F1`-`F24`, `Numpad0`-`Numpad9`, `Space`, `Tab`, `Backspace`,
  `Equal`, `Comma`, etc.
- No L/R modifier distinction. OS-level global-hotkey APIs don't
  surface it (`RegisterHotKey` takes `MOD_CONTROL`, not
  `MOD_LCONTROL`; X11 / Wayland portals deliver "Ctrl held," not
  which side). The accelerator grammar reflects that.

The value is a yip-argv string, whitespace-split, parsed through the
same `Cli` struct the socket already speaks. **No shell.** Means no
`$PATH` lookup, no shell-exec hole, no quoting/interpolation
ambiguity. If you want a post-capture command to run, the right
shape is a future `--post-hook` flag on yip, not a shell line in
the hotkey value.

V1 argv quoting story: whitespace-split only, no quote handling. A
hotkey value of `-o ~/snap %Y.png` works (strftime sees the literal
space and treats it as part of the format string, but the spaces
between `-o`, `~/snap`, `%Y.png` get split into three argv entries).
If users hit a real "I need a literal space in an argument" case,
add `shell-words` parsing then.

### CLI override semantics

CLI flags override `[defaults]`. To turn _off_ a config-set boolean
(e.g. config says `include_cursor = true` but this invocation
shouldn't include it), add `--no-FLAG` siblings to clap for the
defaultable booleans (`--no-include-cursor`, `--no-clipboard`).
Two flags today, more if the allowlist grows.

### `yip config` subcommand group

Four subcommands. Three are daemon-less, one requires a daemon to be
running. Grouping them under one verb namespace keeps the main `yip
--help` clean and makes config operations discoverable together.

```shell
yip config print        # effective config as TOML (defaults + user overrides)
yip config defaults     # built-in defaults as TOML; pipe to seed a config file
yip config reload       # IPC: tell daemon to re-read yip.toml; errors with no daemon
yip config path         # resolved config file path (the directories-crate lookup)
```

Naming choices:

- `defaults` (plural). Singular `default` reads like "make this the
  default" - ambiguous. Plural is what the output literally is.
- `print` over `show`. More concrete about the side effect.
- `yip config reload` over `yip daemon reload`. What's being reloaded
  is the config, not the daemon's wgpu state or capture backend. The
  daemon happens to be the actor; that's an implementation detail.

What's deliberately not here:

- `yip config init` / `--write-default-config`. Replaced by
  `yip config defaults > "$(yip config path)"` - explicit user
  action, no autowrite, see the "Layered defaults" section above for
  the stale-file rationale.
- `yip config edit`. `$EDITOR "$(yip config path)"` is one line.
- `yip config check`. `yip config print` already errors on bad
  config since it has to parse it.
- `yip config print` IPC-asking the running daemon for its
  in-memory config. v1 always reads disk; the discrepancy only
  matters in the window between edit and reload, and the obvious
  next step there is `yip config reload`. Revisit if it becomes a
  footgun.

Reload semantics: new `DaemonMsg::Reload` variant, re-reads
`yip.toml`, swaps the daemon's cached `Config`, unregisters the old
`GlobalHotKey` set, registers the new one. Reload that fails parsing
keeps the previous config in memory and surfaces the parse error in
the IPC reply (so `yip config reload` exits non-zero with the error).
Half-applied config is worse than no reload.

No file-watch in v1. `notify` crate + debounce + editor-rename-event
handling is real cost for a UX win that just saves typing
`yip config reload` on the rare edit. Re-evaluate if config editing
becomes high-frequency.

### Partial-failure policy

Three places this matters at daemon start (and on `yip config reload`):

| failure mode                                     | policy                   |
| ------------------------------------------------ | ------------------------ |
| unknown TOML key (`quailty = 85`)                | hard error               |
| malformed accelerator (`HotKey::from_str` fails) | hard error               |
| OS-level `register` fails (already bound)        | warn to stderr, continue |

Rationale: (i) and (ii) are user config errors that need to be
visible. (iii) is environmental - another app is holding the
accelerator - and refusing to start because Discord has
`Ctrl+Shift+Numpad4` would be a frustrating failure mode. Warning
names each rejected accelerator so the user can decide.

### Which process reads it

Both. The daemon parses `yip.toml` at startup (for `[defaults]` and
`[hotkeys]`) and on `yip config reload`. The one-shot path parses it
when the daemon isn't running, so `[defaults]` applies whether yip
is daemonized or not. New module `src/config.rs` owns the load +
parse + tilde-expand path; both [src/main.rs](src/main.rs) and
[src/daemon/server.rs](src/daemon/server.rs) call into it.

### Open questions

- Wayland portal permission UX (some compositors prompt the user the
  first time a global-hotkey registers via the portal). Punt to
  implementation - we'll know how disruptive it is in practice.
- Whether tilde / `$VAR` expansion in `output` entries handles the
  full sh-style syntax or just `~` and `$HOME`. Lean minimal: just
  `~` and `$HOME`. Add more if users ask.

### Non-goals

- Per-monitor / per-app defaults (e.g. different compression on
  battery). Premature.
- Conditional hotkeys (only-when-fullscreen-app-is-foreground).
  Wayland actively prevents the kind of compositor-state querying
  that needs.
- Profiles / multiple `[defaults]` blocks selected by env var or
  CLI flag. Add when a real use case appears.
- A `yip config init` / `yip config edit` helper. Manually-edited
  TOML works; helpers can come later.

---

## Cross-platform global hotkey registration

**Trigger:** when the configurable-hotkey UX becomes important - roughly,
when there's more than a handful of users wanting "set up yip once,
hotkey works everywhere," OR when the Windows port lands (Win32 has no
"WM-exec-on-keypress" model; hotkey delivery there requires a long-lived
process with a message loop, which is exactly what the daemon is).

**Why:** Linux users today bind hotkeys via their compositor's exec
config (Hyprland: `bind = ..., exec, yip -r -c`). Workable, but
per-compositor, per-user, and easy to forget. Windows users have nothing
equivalent - the daemon owning a global hotkey is the only path to
"install yip -> hotkey works."

**Fix:** add the [`global-hotkey`](https://docs.rs/global-hotkey) crate
(cross-platform: `RegisterHotKey` on Win32, X11 + Wayland portal on
Linux, Cocoa on macOS). On daemon startup, read the `[hotkeys]`
section of `yip.toml` (see the user config file TODO above) mapping
accelerator -> yip-argv string; register each with
`GlobalHotKeyManager`. New `DaemonMsg` variant `Hotkey(Cli)` routes
through the same `handle_request` as a socket-borne `Request`. On
Linux, opt-in - the compositor-exec path keeps working. On Windows,
mandatory.

**Open questions to settle before implementing:**

- Wayland portal permission UX (some compositors prompt the user the
  first time a global-hotkey registers).
- Whether the binary supports both modes simultaneously (compositor
  exec + daemon hotkeys) or whether registering means "stop using your
  WM's bindings for this app."

---

## Install the daemon as a Windows service

**Trigger:** Windows port lands. Not blocking - the current `yip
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
`yip daemon install` / `daemon uninstall` / `daemon start` /
`daemon stop` subcommands on Windows that wrap the SCM APIs; the daemon
itself dispatches through `service_dispatcher::start` instead of the
current `run()`. Linux path stays unchanged (still a foreground process,
optionally adopted by systemd-user units if the user wants it).

The IPC transport is already abstracted ([src/daemon/transport/](src/daemon/transport/)),
so the server's listener loop doesn't change - only the _lifecycle wrapper_
around it does.

**Reference:** [windows-service crate](https://docs.rs/windows-service)
ships a `service_dispatcher` + `ServiceControlHandler` pattern that maps
cleanly onto our existing `run()` + main-loop shape.

---

## Screen recording (region + fullscreen → H.265 MP4)

**Trigger:** any time. User-driven feature; sometimes wants little demo
videos instead of still screenshots.

**Why:** The current capture path is one-shot only. Adding video lets the
same `yip`-from-hotkey flow produce a screencast when the user wants one,
without reaching for a second tool.

Design was walked end-to-end via /grill-me; the below is the resolved
plan, not a sketch.

### CLI surface

A new subcommand `yip rec` parallel to `yip daemon`. Recording has its
own flag namespace so the screenshot CLI's help text stays unpolluted and
the (largely different) output semantics — video file, not PNG, no
clipboard, longer-lived process — don't have to coexist with screenshot
flags.

```shell
yip rec -o PATH                   # picker mode (default)
yip rec -o PATH --fullscreen      # cursor's monitor, no picker
yip rec -o PATH -d N              # monitor N, no picker
yip rec -o PATH -r "X,Y WxH"      # explicit region (must fit single monitor)
yip rec -o PATH -r                # explicit picker (= bare default)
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
- Animated still-image formats (animated WebP, APNG) are an option for
  short clips where MP4 is overkill. WebP-animated needs `libwebp`
  (same dep as phase-2 lossy WebP for screenshots, so they pair).
  APNG is just multi-IDAT PNG and could ride mtpng with frame chunks.
  Out of scope for v1 but the recording pipeline should keep the
  encoder layer pluggable so adding these is mechanical.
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
   layer-shell border surfaces snap into place _just outside_ the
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

`yip rec --fullscreen` (or `-d N` on a single-monitor box, or any case
where the region covers the entire output) has no outside-region space
for the border surfaces or the floating UI. Behavior:

- A transient countdown overlay shows "3… 2… 1…" centered with a small
  hint **"(Esc) to stop recording"**. This overlay is on the same output
  but is torn down _before_ the encoder ingests its first frame, so it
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

- **Process model: standalone.** `yip rec` runs in its own process; the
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
    ([src/capture/dmabuf.rs](src/capture/dmabuf.rs)), hand the resulting
    wgpu texture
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
- **Crash during recording** (yip segfault / SIGKILL): file is left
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

---

## Release workflow (tag push → draft release with archives + checksums)

**Trigger:** any time before the first tagged release. Independent of
the self-updater TODO below — the archives + checksums this produces are
useful for manual installs regardless — but the updater consumes this
exact contract, so they should ship together or this one first.

**Why:** every release is a chance to fuck it up — wrong asset naming,
forgotten platform, mismatched checksums, archive missing the binary.
Automating it from `git tag vX.Y.Z && git push --tags` removes the
manual surface area and makes the contract enforceable in CI.

Design was walked end-to-end via /grill-me; the below is the resolved
plan.

### Lifecycle

Push of a `v*` tag triggers the workflow. Matrix builds run in
parallel, one per (os, arch) target. After all archives are produced
and `checksums.txt` is generated, a **draft** release is created with
auto-generated release notes (`generate_release_notes: true` via
[`softprops/action-gh-release`](https://github.com/softprops/action-gh-release)).
You review the draft on the GitHub UI, tweak notes if needed, click
publish. The draft step is the safety belt against tagging the wrong
commit.

### Build matrix

Native runner per target. No cross-compile from a single runner — each
binary builds on its actual deploy OS so platform-specific linker /
runtime issues surface in CI, not at user-install time.

| runner             | target                       | archive                                        |
| ------------------ | ---------------------------- | ---------------------------------------------- |
| `ubuntu-latest`    | `x86_64-unknown-linux-musl`  | `yip-vX.Y.Z-x86_64-unknown-linux-musl.tar.xz`  |
| `ubuntu-24.04-arm` | `aarch64-unknown-linux-musl` | `yip-vX.Y.Z-aarch64-unknown-linux-musl.tar.xz` |
| `windows-latest`   | `x86_64-pc-windows-msvc`     | `yip-vX.Y.Z-x86_64-pc-windows-msvc.zip`        |
| `windows-latest`   | `aarch64-pc-windows-msvc`    | `yip-vX.Y.Z-aarch64-pc-windows-msvc.zip`       |

The `aarch64-pc-windows-msvc` target cross-compiles from the
x86_64 Windows runner via `rustup target add` — Windows-on-ARM
runners exist but are slower and the cross is well-supported by the
MSVC linker.

Linux targets use musl libc for self-contained binaries. Note that
yip still dynamically links libwayland-client, libgbm, libvulkan,
and libxkbcommon at runtime — "static everything" was never on the
table for a Wayland app — but musl libc means the binary doesn't
depend on the user's glibc version, runs on Alpine, and survives
ABI shifts in the libc itself.

No macOS targets in v1 — the capture and picker backends don't
exist on macOS yet; building a binary that can't capture anything is
pure churn.

### Asset contract

- Archive: `yip-v<VERSION>-<TARGET_TRIPLE>.tar.xz` (Linux) /
  `.zip` (Windows). Target triple is the rustc target verbatim
  (the self-updater's default matcher relies on this).
- Archive contents: just the `yip` binary. LICENSE and README
  live in the repo; no need to duplicate them per-archive.
- `checksums.txt`: one line per archive, format `<sha256>  <filename>`
  (two-space separator, matches `sha256sum` output). Uploaded as a
  release asset alongside the archives.

The updater fetches `checksums.txt` first, parses out the line
matching its target triple, then downloads + verifies that archive.

### Workflow shape

User has a starting workflow from a prior project that handles most
of the structure (tag trigger, matrix build with musl-tools install,
native runners, `Swatinem/rust-cache`, `softprops/action-gh-release`
for the draft release with auto-generated notes). Adaptations needed:

1. **Drop the macOS matrix entries + the universal-binary job.**
   No macOS backend yet.
2. **Switch `artifact:` naming from friendly names** (`nowplaying-linux-amd64`)
   **to target-triple format** (`yip-vX.Y.Z-x86_64-unknown-linux-musl.tar.xz`)
   per the updater contract above.
3. **Add archive step per OS** between build and upload:
   `tar -cJf <archive>.tar.xz <binary>` on Linux,
   `Compress-Archive -Path <binary> -DestinationPath <archive>.zip`
   on Windows (or `7z a` if PowerShell is awkward).
4. **Add checksums job** that runs after `build`: downloads all
   archive artifacts via `actions/download-artifact`, runs
   `sha256sum *.tar.xz *.zip > checksums.txt`, uploads
   `checksums.txt` alongside the archives in the release job's
   `files:` list.

The reference workflow already installs `musl-tools` conditionally
on Linux runners — that step carries over unchanged.

### Workflow non-goals

- macOS targets (no backend exists yet; re-add when it does).
- Cross-compile via `cross` or `cargo-zigbuild` from one runner.
  Native runners cost more CI minutes but produce binaries built on
  their actual deploy environment.
- Detached signature (GPG / minisign / sigstore). The agreed
  verification path is sha256-only — see the self-updater TODO's
  "Verification" section.
- Auto-publish. The draft + manual-click is the explicit safety belt.
- Source tarball / `cargo publish` step. Separate concern.

---

## Self-updater (`yip update` subcommand)

**Trigger:** Windows backend lands, AND the release-workflow TODO above
has shipped. A self-updater on a Linux-only tool is half-useful —
distros, cargo, and the user's package manager already cover most
install paths. On Windows the same users have no equivalent, so the
cross-platform port is when this starts paying back.

**Why:** Cross-platform CLI tools that ship through GitHub Releases
need a way to update themselves. Linux users typically lean on cargo
install or distro packages; Windows users do not. Without a built-in
updater, the Windows install story is "download the .zip, extract it,
add it to PATH, do that again every release."

Design was walked end-to-end via /grill-me; the below is the resolved
plan.

### Subcommand surface

```shell
yip update                        # check + install latest stable
yip update --pre                  # include pre-releases
yip update --version vX.Y.Z       # pin / downgrade
yip update --check                # exit 0 if already latest, 1 if newer exists; no install
```

Mirrors the existing flag style in [src/cli.rs](src/cli.rs). The
subcommand is dispatched pre-clap in [src/main.rs](src/main.rs) the
same way `yip daemon` already is, so the existing `-r` / `-d` / `-o`
grammar stays untouched.

### Source + asset convention

GitHub Releases on the yip repo. Each release ships the four archives
the release-workflow TODO above defines:

- `yip-vX.Y.Z-x86_64-unknown-linux-musl.tar.xz`
- `yip-vX.Y.Z-aarch64-unknown-linux-musl.tar.xz`
- `yip-vX.Y.Z-x86_64-pc-windows-msvc.zip`
- `yip-vX.Y.Z-aarch64-pc-windows-msvc.zip`

Plus a `checksums.txt` listing sha256 + filename for every asset.

Asset naming uses the rustc target triple verbatim so the
`self_update` crate's default matcher finds the right one without
custom regex. Archives because (a) self_update expects them by default
and (b) ~halves download size on a binary that's already lto+strip'd
to a few MB.

### Verification

sha256 from the release's `checksums.txt`. Updater downloads
checksums.txt over HTTPS, finds the line matching the asset, verifies
the downloaded archive matches before extracting and swapping.

This catches in-flight corruption and tampered mirrors. It does not
defend against a compromised GitHub account — defending against that
needs detached signatures, deferred until/unless we have actual reason
to worry about it (i.e. real users + non-toy threat model).

### Channel

Stable only by default. Pre-releases (anything GitHub marks
`prerelease: true`) are skipped unless `--pre` is passed. Same mental
model as `cargo install` without an explicit `--version` opting into
pre-releases.

### Refusal policy

Pre-flight check: is the path returned by `std::env::current_exe()`
writable by the current user? If not, bail before downloading with a
hint naming the likely cause:

- root-owned in `/usr/bin` or `/usr/local/bin` → "installed via your
  package manager; update through it"
- under `~/.cargo/bin` → "installed via cargo; `cargo install --force
yip` to update"
- otherwise → "the yip binary at $PATH is not writable; chmod or move
  it before updating"

No path heuristic deny-list. Writability is the actual constraint;
hinting based on the path is just to give the right next-step advice.

### Post-update behavior

After a successful swap: print `yip: updated to vX.Y.Z` on stderr and
exit 0. Do **not** auto-restart the daemon. If a daemon is running, it
keeps using the in-memory image of the old binary until the user
restarts it; print a second stderr line noting this (`yip-daemon is
running at PID N; restart it for the update to take effect`) when the
socket at [src/daemon/transport/](src/daemon/transport/) responds.

Rationale: the daemon is a long-lived process the user explicitly
launched. Killing it from `yip update` would surprise users who had
active picker sessions. Telling them to restart is honest.

### Implementation

[`self_update`](https://docs.rs/self_update) crate, configured for
GitHub Releases + tar.xz/zip extraction + sha256 verify. Pulls in
reqwest + native-tls (or rustls) + zip + tempfile; meaningful binary
growth (~1MB+), but the alternative is reimplementing what self_update
already does correctly across both OSes (the `self_replace` rename-
then-write dance on Windows is fiddly enough to be worth offloading).

Wire the subcommand dispatch in [src/main.rs](src/main.rs), put the
implementation under `src/update.rs` (new top-level module — neutral
across platforms, like [src/gpu.rs](src/gpu.rs) and
[src/pipeline.rs](src/pipeline.rs)). No platform-specific code at the
boundary: `self_update` handles the per-OS replacement internally.

### Out of scope

- Background / on-launch update checks. Subcommand only; no network
  traffic on screenshot invocations.
- Auto-restart of a running daemon. Print, don't act.
- Detached signature verification. Sha256 is sufficient until the
  threat model says otherwise.
- Cross-version migration (config files, cache invalidation). Not a
  concern at 0.x; revisit if/when on-disk state grows.
- Distro / cargo / package-manager-installed binaries. Refused
  pre-flight; updates through their respective channels.
