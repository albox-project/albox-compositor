# albox-compositor

Rust Wayland compositor scaffold for Albox. This is child 1 of T720: it establishes the
workspace, pins Smithay 0.7.0, and proves a real xdg-shell client can configure, ack,
attach an shm buffer, be composited, and receive a frame callback. The board backend,
keyboard and IR remote input, and launcher policy are implemented too. There is no SGC
bridge.

## Workspace

- `crates/albox-compositor-core`: Smithay state and protocol handlers.
- `bins/albox-compositor`: host-only winit backend. Requires `--features host`.
- `tests`: headless protocol test and host smoke client/script.

The working branch is `main`; task work lands as one reviewed commit on a task branch.
The repository is Unlicensed (public domain); each manifest declares `license = "Unlicense"`.

## Dependencies

Host builds need a Rust toolchain >= 1.80.1 and the native libraries used by Smithay's
winit/GL backend (X11 or Wayland client libraries, EGL/GL, xkbcommon). The headless test
needs only a Unix socket and a private runtime directory.

Smithay is pinned to exactly 0.7.0 with only the features used here:
`wayland_frontend`, `renderer_test`, `backend_winit` (which pulls its GL/EGL dependencies).
The `drm` feature adds Smithay's DRM, GBM, EGL, GL, udev, libinput and libseat features,
and the compositor then offers dmabuf to clients. Layer-shell is not implemented.

### Yocto cross-Rust check (board packaging, not this row)

Smithay 0.7.0 declares `rust-version = "1.80.1"`. The active Yocto tree includes
`meta-lts-mixins` with a newer Rust recipe, while poky's default is `rust_1.75.0.bb`.
No configured BitBake build environment was available on this host, so the effective
provider was **not verified** here. Before packaging for the board, run in a configured
Yocto build environment:

```sh
bitbake -e rust | grep '^PV='
```

The reported `PV` must be >= 1.80.1; otherwise select the newer provider first. This row
does not build Yocto and does not modify that tree.

## Runtime directory and socket

`RuntimeDir::prepare()` uses `XDG_RUNTIME_DIR` only when it exists, is owned by the current
uid, and is mode 0700. Otherwise it creates a private 0700 directory under the system temp
dir and owns it. The compositor binds `albox-compositor-0` inside that directory and
refuses to start if the socket path already exists. It never unlinks a foreign socket and
only removes the runtime directory it created itself. The parent process's `DISPLAY`,
`WAYLAND_DISPLAY`, and `XDG_RUNTIME_DIR` stay intact until winit connects; the child
Wayland client receives only the compositor's socket/runtime values.

## Protocol scope

The server advertises `wl_compositor`, `wl_subcompositor`, `wl_shm`, `wl_output`, `wl_seat`,
and `xdg_wm_base`. It sends an initial xdg configure before the client attaches a buffer,
requires the client's ack, maps surfaces on buffer commit, composites committed shm content
onto one nested output, and sends `wl_surface.frame` callbacks only after a render tick.
Client disconnect unmaps surfaces. The seat has a keyboard, but no pointer or touch.
Navigation keys from a keyboard or IR remote go to the focused window; the rules are in
[`docs/control.md`](docs/control.md). The DRM/udev backend is described under
"Board DRM backend" below.

## Tests

Headless, no parent display needed:

```sh
cargo test --workspace --features host -- --nocapture
```

The named test `xdg_configure_ack_commit_render_frame_cleanup` uses a real Wayland socket
and a real `wayland-client` xdg-shell/shm client. It asserts the event order
configure -> ack -> commit -> render -> frame, samples a nonblank shm pixel from the
compositor side, and verifies cleanup. It does not require a desktop session.

Host smoke (requires a parent `DISPLAY` or `WAYLAND_DISPLAY` and a working winit/GL backend):

```sh
./tests/smoke-host.sh
```

The script starts the compositor, launches the real xdg client against its private socket,
requires the client to draw a green shm frame and receive a frame callback, requires the
compositor to print a sampled nonblank pixel marker, then prints `HOST_XDG_OK`. With no
parent display it exits nonzero and prints no success marker. This is host evidence only,
not board GPU/HDMI proof.

## Board DRM backend (T723)

The `drm` feature builds the board backend: libseat session + libinput via udev,
GBM/EGL GLES rendering, one connected HDMI connector, preferred DRM mode with a
documented fallback, and KMS page flips. Frame callbacks are sent as soon as a
frame is rendered, before the GPU wait and the page flip. If the render changed no
pixels, the 16 ms timer sends them. If the render fails, no callback is sent.
`BOARD_DRM_FLIP_COMPLETE` is printed only after a successful `frame_submitted`.
The flip lines (`BOARD_DRM_FLIP_QUEUED` and `BOARD_DRM_FLIP_COMPLETE`) are printed for the
first 8 flips after the kind of picture changes. With the debug log on, they are printed for
every flip.
On a real `PauseSession` the DRM device is paused and dropped;
on `ActivateSession` the card is reopened through libseat, the HDMI output is
reinitialised, and a fresh frame is queued. Pixman is not a success path.

Scanout format negotiation (board failure fix): the backend queries the primary
plane's DRM formats and the actual EGL renderable formats, intersects them in a
stable priority order (8-bit RGB first), logs both lists and the selected
`DrmOutput::format()`, then lets Smithay test GBM allocation and modifiers. It no
longer picks the first arbitrary EGL format (the board previously selected AB4H,
a 64-bit half-float format the plane cannot scan out). Note Smithay 0.7's
`DrmOutput::format()` returns only the fourcc; modifier diagnostics come from the
plane/allocator logs.

Mode choice: the EDID preferred HDMI mode is used by default and all modes are
logged. On the observed LC34G55T EDID this is 1720x1440@60, not a bug. To select
a TV-compatible mode explicitly, set `ALBOX_DRM_MODE=1920x1080@60` (or
`ALBOX_DRM_MODE=1280x720`); an ambiguous or unsupported request fails with the
available mode list.

Build (host compile only; native syslibs required):

```sh
cargo check --workspace --features drm
cargo tree -e features --no-default-features --features drm
cargo test --workspace --features host -- --nocapture
```

Board prerequisites on solovox-z8pro: SGC fully stopped, seatd running with
`/dev/dri/card0` plus `/dev/dri/renderD128` accessible through mdev,
`/sys/class/input/event0/device/name=sunxi-ir`, two usable VTs, a connected HDMI
display, and working Mali GBM/EGL/GLES with dmabuf import formats. BusyBox on the
image has no `pkg-config`, `fgconsole`, `by-path` links or C compiler, so the smoke
script checks runtime nodes/libraries and expects a prebuilt client. The
compositor consumes seatd/libseat and the wayland runtime libraries from the board
image; a host check never substitutes for a board build and run.

The self-contained xdg/EGL client is built off-board when the image has no
compiler. Its xdg-shell bindings are vendored under `tests/board/**`:

```sh
cd tests/board
wayland-scanner private-code /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml xdg-shell-protocol.c
wayland-scanner client-header /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml xdg-shell-client-protocol.h
CC=aarch64-linux-gnu-gcc SYSROOT=/path/to/board-sysroot ./build-egl-client.sh
```

Started with `--alpha`, the client fills the screen with a moving picture in an
alpha format. It has a half-transparent band and an area with alpha 0, both with a
colour. Use it to check direct scanout: the picture must look the same with a copy
and without one, and the launcher must not show through.

Board proof:

```sh
./tests/board/smoke-drm.sh
```

The script requires the plane/EGL format intersection and selected scanout log,
the trusted preconnected `xdg_toplevel` configuring before draw, two checked
distinct GL draws (red, blue) tied to ordered queued/vblank-completed flip IDs,
all six physical rc-core UP/ENTER/ESC down/up events observed by the focused
client, distinct serial operator steps `chvt 2` then `chvt 1` with observed
`PAUSE`/teardown and fresh notifier/reacquire, a new green post-restore draw and
completed flip, and an interactive operator confirmation naming the three colors
and the restore flip ID. Only then does it print `BOARD_DRM_FRAME_OK`. Without a
genuine session revoke it prints `BOARD_SEAT_REVOKE_UNAVAILABLE` and fails; absent
IR, GL, HDMI, or visual confirmation also fail. Pixman is never a success path.

Plan 3 board-failure fixes: dmabuf feedback now advertises the selected EGL GPU
render node (`/dev/dri/renderD128`) and its `dev_t` instead of the sun4i display
card, and reuses the same feedback global on session restore. Trusted xdg
toplevel membership survives the client's initial empty commit, so the later
GPU buffer commit can enter the kiosk render list. Import accept/reject and
per-surface render element counts are logged; only successful client-content
renders produce `CLIENT_CONTENT` flips, and flip IDs no longer reset on DRM
reacquire. The EGL client binds dmabuf feedback, rejects software renderers,
requests frame callbacks for pacing, and keeps running for physical keys and
post-restore repaint. The board script requires GPU render-node feedback, a
verified Panfrost/Mali renderer, ordered distinct-colour client-content flips,
all six focused key transitions, real session pause/activate, and a fresh
completed post-restore content flip before `BOARD_DRM_FRAME_OK`.

Verification status: host tests pass; the aarch64-musl cross-target workspace
check against the configured Yocto recipe sysroot passes; the DRM-only feature
tree has no `backend_winit`; shell syntax and a local EGL client build pass.
Board proof remains **unverified in this environment**: solovox-z8pro access,
the deployed board binary/client, physical IR operator and serial `chvt` steps
are required. No timestamped board transcript exists yet, so no board success
is claimed by this commit.

## License

Public domain (Unlicense). No push to the remote is performed by this work; the human
controls publication.

## T723 analyst-4 repair: remote key offset and post-resume proof

Smithay's libinput backend reports XKB keycodes (evdev + 8); `udev::run` now
subtracts 8 once before `dispatch_evdev_key`, drops key events while the seat is
inactive or no keyboard device is present, and logs `BOARD_INPUT_KEY` per event.
Activation marks the seat active and restores launcher focus only after DRM and
the vblank notifier are re-established. `smoke-drm.sh` judges post-resume keys
only after the client logs `BOARD_EGL_CLIENT_POST_REACQUIRE_ARM`. No board run
has been done for this commit: board proof is unverified.

## App-start config

The compositor starts every program named by `/etc/albox-compositor/compositor.toml` (override the path
with `ALBOX_COMPOSITOR_CONFIG`). There is no role: zero or more `[[apps]]` entries, each just a
program to start, once the output and Wayland socket are ready, in file order:

```toml
[[apps]]
command = "/usr/bin/albox-launcher"   # absolute path, no shell
args = []
restart = "always"           # always (default) | on-failure | never
[apps.env]
ALBOX_DATA_ROOT = "/path"

[[apps]]
command = "/usr/bin/some-helper"
restart = "never"
```

**Kiosk app = the first entry.** Only entry 0 gets a fresh socketpair on fd 3
(`WAYLAND_SOCKET=3`) and is trusted: it gets the full-output toplevel and the IR/keyboard
focus. Later entries are helpers: they connect over the public socket (`WAYLAND_SOCKET` is
removed from their environment), are never trusted, and once the kiosk app is trusted their
toplevels are not shown and get no kiosk keys. Public-socket clients are never trusted;
`ALBOX_TRUST_FIRST_CLIENT` is a host test shortcut that is ignored when any app is configured.
Window stacking among several apps is out of scope (later apps-stack row).

**Restart.** `always` respawns after a 250ms..5s backoff (reset after 30s healthy), including
after spawn failures; `on-failure` respawns after a spawn failure, a non-zero/signal exit or
(entry 0) a kiosk disconnect, not after a clean exit; `never` starts once and never retries.
With `never`/`on-failure` on entry 0 the kiosk can stay blank until an external restart.

**Isolation.** Each entry is supervised independently; a spawn failure or crash affects only
that entry and is logged per app (`APP_SPAWNED`/`APP_EXITED`/`APP_SPAWN_FAILED`/`APP_RESTART_IN`/
`APP_REAPED index=N program=...`; entry 0 keeps the `LAUNCHER_*` markers with `index=0`).
Losing kiosk trust never kills or reschedules helpers. An absent *default*
`/etc/albox-compositor/compositor.toml` logs `CONFIG_MISSING path=...` and runs app-less. An explicit
`ALBOX_COMPOSITOR_CONFIG` that is missing or unreadable, or any invalid file, logs
`CONFIG_MISSING`/`CONFIG_INVALID path=... reason=...` (unknown fields such as `role` are invalid)
and the process exits 3 before any display, seat or DRM resource is acquired.

**Shutdown and exit statuses.** SIGTERM and SIGINT (one handler, both backends) stop respawning,
kill and reap every app in config order (`LAUNCHER_REAPED`/`APP_REAPED`), tear DRM down once
(`BOARD_DRM_TEARDOWN`) and exit 0. Other statuses: 1 a DRM backend error (`BOARD_DRM_FATAL`),
2 a backend feature selection error, 3 a config error. The DRM teardown on a real board is
verified on the board, not by the host test. `albox-compositor --version` prints
`albox-compositor <version> <git hash|unknown>`; the hash is the compile-time environment variable
`ALBOX_GIT_HASH` (the recipe sets it; unset or empty prints `unknown`).

**Overrides.** `ALBOX_LAUNCHER`/`ALBOX_KIOSK_LAUNCHER` (host) and `ALBOX_BOARD_CLIENT` (DRM)
replace only entry 0's program (args from `ALBOX_LAUNCHER_ARGS`), creating entry 0 when the file
has none; entry 0's env/restart and entries 1.. still start. To isolate a board smoke from
helpers set `ALBOX_COMPOSITOR_CONFIG` to an empty file.
