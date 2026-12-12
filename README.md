# albox-compositor

Rust Wayland compositor scaffold for Albox. This is child 1 of T720: it establishes the
workspace, pins Smithay 0.7.0, and proves a real xdg-shell client can configure, ack,
attach an shm buffer, be composited, and receive a frame callback. It does not implement
the board backend, input devices, launcher policy, or an SGC bridge.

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
No DRM, udev, libseat, libinput, layer-shell, or dmabuf features are enabled.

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
Client disconnect unmaps surfaces. Seat capabilities are advertised without routing input;
focus, keyboard, mouse and IR mapping are T722. No DRM/udev backend (T723).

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

## License

Public domain (Unlicense). No push to the remote is performed by this work; the human
controls publication.
