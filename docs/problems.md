# Problems and solutions

Problems met in this compositor, and what we did about them. Search here before
you debug.

"The board" is the Z8 Pro: Mali-G31 GPU with the panfrost driver, and a separate
sun4i display device. Measurements were made on it at 1720x1440, 60 Hz, with
the GPU at 432 MHz.

## Open problems

- [Fullscreen animations do not reach 60 FPS](#fullscreen-animations-do-not-reach-60-fps)
- [If the flip event never arrives, the screen freezes](#if-the-flip-event-never-arrives-the-screen-freezes)
- [Without a monitor at start, the compositor exits](#without-a-monitor-at-start-the-compositor-exits)
- [A new monitor does not get its own mode](#a-new-monitor-does-not-get-its-own-mode)
- [A shared memory client is killed: "Failed to mmap fd"](#a-shared-memory-client-is-killed-failed-to-mmap-fd)
- [A launcher with two windows can lose the keys](#a-launcher-with-two-windows-can-lose-the-keys)
- [A key held during a focus change shows up in the next client](#a-key-held-during-a-focus-change-shows-up-in-the-next-client)
- [Only a few keys reach apps](#only-a-few-keys-reach-apps)
- [The kiosk tests fail together without `XDG_RUNTIME_DIR`](#the-kiosk-tests-fail-together-without-xdg_runtime_dir)
- [The board smoke test cannot pass](#the-board-smoke-test-cannot-pass)

## How to add an entry

Copy this block to the end of the matching area:

```markdown
### Short name of the problem

- **Symptom:** what you see.
- **Cause:** why it happens. Start with "Likely:" if it is not proven.
- **Solution:** what fixed it, with the commit. For an open problem: the
  workaround, or "None yet".
- **Status:** solved, open, or not possible.
- **Proof:** the test, log line or measurement. Leave it out if there is none.
```

- Use short, plain sentences.
- Do not use task ids or personal names. Commit hashes are fine.
- When an open problem is solved, change its entry. Do not add a second one.
- Keep the list of open problems above in step with the entries.

## Display and rendering

### The compositor exits at start: "No supported plane buffer format found"

- **Symptom:** no picture. The log ends with this error.
- **Cause:** we took the first format that EGL offers. On the board that is
  AB4H, a 64-bit float format, and the display plane cannot show it.
- **Solution:** use only formats that both the plane and EGL support, and try
  8-bit RGB first (334260d).
- **Status:** solved.
- **Proof:** the board log shows XR24 selected and page flips completing.

### A client draws in software although the board has a GPU

- **Symptom:** the client reports `softpipe` as its renderer.
- **Cause:** the display and the GPU are two devices on this board. Our dmabuf
  feedback named the display device, so Mesa found no GPU there.
- **Solution:** name the GPU render node, `/dev/dri/renderD128`, in the feedback
  (334260d).
- **Status:** solved.
- **Proof:** the board client reports `Mali-G31 (Panfrost)`.

### Page flips complete but only the background is visible

- **Symptom:** the log shows completed flips, but no client is on the screen.
- **Cause:** a flip that only clears the screen also completes. We counted it as
  success.
- **Solution:** each flip line has a kind: `CLIENT_CONTENT`, `CLEAR_ONLY` or
  `ERROR_SCREEN`. Only `CLIENT_CONTENT` proves that a client was drawn
  (334260d, 8688c47).
- **Status:** solved.

### Animations are slow because clients wait for a timer

- **Symptom:** the launcher ran at about 14 FPS, but it needed only about 5 ms of
  CPU time per frame.
- **Cause:** we read from and wrote to clients only in a 16 ms timer. Each frame
  waited for the timer twice: once for the frame callback, once for the commit.
- **Solution:** handle clients as soon as they write, render on commit and on
  vblank, and send frame callbacks before waiting for the GPU (d789314).
- **Status:** solved. What limits the frame rate now is the next entry.
- **Proof:** on the board the launcher frame interval went from 70-76 ms to
  49-50 ms. The median key delay went from 1-13 ms to 0.1-0.2 ms.

### Fullscreen animations do not reach 60 FPS

- **Symptom:** the launcher's drawer animation runs at about 35 FPS and its app
  grid animation at about 31 FPS.
- **Cause:** the GPU is the limit. One frame takes about 20 ms (drawer) or 24 ms
  (app grid) in the launcher, plus about 7 ms in the compositor. 60 FPS allows
  16.7 ms for both together.
- **Solution:** none yet. A lighter launcher already brought the drawer from
  about 39 ms and 20 FPS to these numbers. To remove the 7 ms, see
  [the frame copy](#the-compositor-copies-every-frame-before-the-display-shows-it).
- **Status:** open.
- **Proof:** panfrost per-process GPU counters and page flip times on the board.

### Every client frame caused two page flips

- **Symptom:** the log shows two `CLIENT_CONTENT` flips for one client commit.
- **Cause:** we also rendered when nothing was new. The buffer we then draw into
  is two frames old, so smithay repaints the last change and queues a second,
  identical picture.
- **Solution:** render only when something changed (d789314).
- **Status:** solved.
- **Proof:** test `one_flip_per_commit`. The board shows one flip per commit.

### The compositor used CPU time while nothing moved

- **Symptom:** 4 to 7% of one core with a still picture.
- **Cause:** every timer tick rendered, printed a line and copied an event list
  that never stopped growing.
- **Solution:** an idle tick renders nothing. The event list holds at most 4096
  entries (d789314).
- **Status:** solved.
- **Proof:** test `idle_tick_skips_render`. The board shows `renders=0` and
  0.5-0.7% of one core.

### A failed page flip could lose the last frame

- **Symptom:** the screen would keep the old picture until the next change. Found
  by reading the code, not seen on the board.
- **Cause:** smithay counts the frame as drawn before the flip can fail. The next
  render then finds nothing to do.
- **Solution:** after a failed or lost flip, reset the buffers and repaint
  everything on the next tick (d789314).
- **Status:** solved.
- **Proof:** tests `failed_queue_without_reset_loses_the_frame`,
  `failed_queue_is_repainted_on_the_next_tick` and `lost_flip_is_repainted`.
  They use a fake display, not the real one.

### If the flip event never arrives, the screen freezes

- **Symptom:** no new frame would be drawn. Found by reading the code, never seen.
- **Cause:** we wait for the event of the last flip and have no timeout.
- **Solution:** none yet. We accept this until it is seen.
- **Status:** open.

### The frame statistics showed no buffers and no commit delay

- **Symptom:** the debug log showed `dmabuf=0 shm=0` and a delay of 0 ms. This led
  us to the wrong conclusion that the GPU was not the limit.
- **Cause:** smithay takes the buffer out of the surface state during a commit.
  Our statistics looked for it after that.
- **Solution:** read the buffer type first (d789314). The fault was in 2c5bd59.
- **Status:** solved.
- **Proof:** test `commit_counts_buffer_type_and_marks_dirty`. The board shows
  `dmabuf` above 0.

### The system log fills up while an app moves

- **Symptom:** at 59 frames per second, the 5 MB of system log on the SD card
  covered only about 16 minutes. The messages of other services were lost.
- **Cause:** we printed two lines to stdout for every page flip. Stdout goes to the
  system log.
- **Solution:** print them only for the first 8 flips after the kind of picture
  changes. With the debug log on, print all of them.
- **Status:** solved.
- **Proof:** test `stdout_reports_only_the_first_flips_of_a_kind`. On the board,
  120 s of animation added 51 log lines.

### Display errors fill the log after a console switch

- **Symptom:** after a switch to a text console and back, `BOARD_DRM_EVENT_ERROR`
  is logged up to once per frame.
- **Cause:** each return opens the display again and adds a new event
  source, but the source of the old, paused device stayed in the event loop.
- **Solution:** remove the old event source when the session pauses.
- **Status:** solved.
- **Proof:** on the board, the old code watched 2 and then 3 display devices after
  one and two switches. With the fix it stays at 1, and there was no error in 7
  switches.

### Without a monitor at start, the compositor exits

- **Symptom:** `BOARD_DRM_FATAL no connected HDMI connector`, then exit code 1.
  Found by reading the code, not seen on the board.
- **Cause:** we look for a connected HDMI monitor once at start and treat "none"
  as a fatal error.
- **Solution:** none yet. Connect the monitor before the start.
- **Status:** open.

### A new monitor does not get its own mode

- **Symptom:** after the monitor is changed while the compositor runs, the old
  screen mode stays. Found by reading the code, not seen on the board.
- **Cause:** we choose the mode only when we open the display. On a hotplug event
  we only activate the display again and repaint.
- **Solution:** none yet. Restart the compositor to choose the mode again.
- **Status:** open.

### The compositor copies every frame before the display shows it

- **Symptom:** every frame costs about 7 ms of extra GPU time in the compositor,
  even for a fullscreen app.
- **Cause:** two things. The display (sun4i mixers) has no IOMMU in the board's
  device tree, so it takes only physically contiguous (CMA) buffers, and buffers
  from the GPU driver (panfrost) are scattered. And the compositor never offered a
  client buffer to the display: smithay refuses buffers that do not carry the node
  of the display card, and clients did not know the display needs LINEAR.
- **Solution:** the compositor part is written. At start it tests if the display
  takes four GPU buffers (`BOARD_DRM_SCANOUT ready=`). If so, clients are told to
  prefer LINEAR, and a fullscreen app's buffer goes straight to the display if it
  has the exact size and line length of the compositor's own buffers. All other
  buffers are copied as before, in the same frame. The app in front then counts as
  opaque, so the launcher does not show through it. This needs a kernel with the
  IOMMU on for the display. Without it, every frame is copied as before.
- **Status:** solved, with that kernel.
- **Proof:** a scanout import test on the board. Panfrost buffers were accepted
  0 of 4 times without the IOMMU and 4 of 4 times with it. A 10-minute animation,
  compositor restarts and an HDMI unplug ran with the IOMMU and no page faults.
  With both parts, on the same kernel at 3440x1440 and 100 Hz, kmscube went from 26
  to 58.8 frames per second (3 runs each). Every frame was direct (`direct` in
  `COMPOSITOR_PRESENT_STATS`), and the compositor used no GPU time. The tests in
  `scanout.rs` check the rules.

## Windows and surfaces

### The launcher connects but is never shown or focused

- **Symptom:** the client runs, but it gets no keyboard focus.
- **Cause:** a client makes one commit without a buffer before its first picture.
  This is normal in xdg-shell. We treated it as an unmap and stopped trusting the
  client.
- **Solution:** only a commit after a first buffer can be an unmap (e4fe6e0,
  334260d).
- **Status:** solved.
- **Proof:** test `initial_empty_commit_keeps_trust_and_real_unmap_revokes_it`.

### The launcher is small and sits in the top left corner

- **Symptom:** the launcher does not fill the screen.
- **Cause:** the configure event had no size, so the client chose its own.
- **Solution:** configure the launcher as fullscreen with the output size, and
  send it again when the mode changes (96a9f65).
- **Status:** solved.
- **Proof:** test `trusted_launcher_is_configured_fullscreen_at_output_size`.

### An app has to guess the screen size

- **Symptom:** an app can open too small, because its first configure event has no
  size. Found by reading the code.
- **Cause:** we sent the output size only to the launcher.
- **Solution:** configure the windows of labelled apps like the launcher's:
  fullscreen, with the output size, and again when the mode changes. Other clients
  still choose their own size.
- **Status:** solved.
- **Proof:** test `labelled_app_is_configured_fullscreen_at_output_size`. On the
  board, the test client got 3440x1440.

### After Home, the app still covers the launcher

- **Symptom:** the launcher has the focus, but the app stays visible. Found in
  review, by reading the code.
- **Cause:** Home changed only the keyboard focus, not what was drawn. Focus could
  also go to a launcher that had no picture.
- **Solution:** keep one foreground window and use it for drawing and for focus.
  Only a window with a buffer can get the focus (ba6de47).
- **Status:** solved.
- **Proof:** tests `kiosk_two_apps_home_exit_foreground_and_keys` and
  `kiosk_unmapped_launcher_no_fallback_keys`.

### A commit without a new buffer hides the window

- **Symptom:** a client that commits other state, but no new buffer, loses its
  place on the screen and its focus. Reproduced: an app in front that commits
  once without a new buffer loses the screen and focus to the launcher.
- **Cause:** we take "no new buffer in this commit" as an unmap. In Wayland only a
  null buffer unmaps a window.
- **Solution:** only a null buffer, the end of the window role or a destroyed
  surface unmaps a window. A commit that attaches nothing changes neither the
  screen nor the focus (2b15a91).
- **Status:** solved. Checked on the board in an image with 2b15a91 and 291c1cb:
  apps opened from the launcher stayed on screen and kept the keys, and the board
  smoke test passed.
- **Proof:** tests `commit_without_a_buffer_keeps_the_app_in_front`,
  `null_buffer_still_unmaps_after_commits_without_a_buffer` and
  `closed_subsurfaces_do_not_stay_in_the_list`.

### Keys go nowhere after an app closes its window

- **Symptom:** the app still runs and the launcher is visible, but it gets no
  keys until Home is pressed.
- **Cause:** we did not notice that the window had ended, so the focus stayed on
  it.
- **Solution:** the end of a window role, or a destroyed surface, unmaps the
  window and gives the focus back to the launcher (2b15a91).
- **Status:** solved. Checked on the board in an image with 2b15a91 and 291c1cb:
  apps opened from the launcher stayed on screen and kept the keys, and the board
  smoke test passed.
- **Proof:** tests `destroyed_window_role_unmaps_the_app` and
  `destroyed_surface_of_an_app_in_front_gives_the_launcher_the_focus_once`.

### A shared memory client is killed: "Failed to mmap fd"

- **Symptom:** the client gets a `wl_shm` protocol error and exits.
- **Cause:** smithay 0.7.0 maps client memory for reading and writing. Linux
  refuses this if the client sealed the memory against writing (`F_SEAL_WRITE`).
- **Solution:** the client must not use the write seal. Seals against growing and
  shrinking are fine. The limit in the compositor remains.
- **Status:** open. The client we hit it with is fixed.
- **Proof:** the client's test fails with the write seal and passes without it.
  After the fix its first picture appeared on the board.

### An app opened from the launcher never appears

- **Symptom:** the app runs, but the launcher stays on the screen.
- **Cause:** an app is shown only after `activate_app`. Right after a launch it
  has no window yet, and the request was refused.
- **Solution:** the compositor keeps the request for 30 seconds and shows the app
  when its first window appears (291c1cb). The dispatcher sends `activate_app`
  after a launch.
- **Status:** solved.
- **Proof:** test `pending_activation_shows_the_app_when_its_window_appears`. On
  the board, OK on a test app shows it, Home returns to the launcher, and opening
  it again brings the running app back without a second copy.

### A launcher with two windows can lose the keys

- **Symptom:** Likely: if the launcher has two windows and the focused one
  closes, the launcher gets no keys until Home. Found by reading the code, not
  reproduced.
- **Cause:** Likely: on unmap, the focus goes back to the launcher only through
  the window that closed (the focus handover after an unmap in `state.rs`). Keys
  were already lost there before 2b15a91.
- **Solution:** None yet.
- **Status:** open.

## Input

### Remote keys do nothing on the board

- **Symptom:** key events arrive, but no key is recognised.
- **Cause:** smithay reports XKB key codes. They are the kernel codes plus 8.
- **Solution:** subtract 8 once, where the event enters (334260d).
- **Status:** solved.
- **Proof:** test `xkb_remote_codes_map_to_routed_evdev_codes`, and a run with the
  real remote on the board.

### No key works after a switch to a text console and back

- **Symptom:** after `chvt` to another console and back, the picture returns, but
  every key is ignored until the compositor restarts.
- **Cause:** the session takes the input devices away during the switch. libinput
  drops them and opens them again only when it is told to. We never did that.
- **Solution:** suspend libinput when the session pauses, and resume it when the
  session is active again.
- **Status:** solved.
- **Proof:** on the board, all 6 input devices came back and injected keys worked
  after 7 of 7 switches. With the old code none came back.

### Input devices are not reported until the first key press

- **Symptom:** the log shows no input device after start. All of them appear at
  the first key press.
- **Cause:** libinput puts the first devices in a queue but does not wake the
  event loop.
- **Solution:** empty this queue right after the seat is assigned (056ba0a).
- **Status:** solved.
- **Proof:** a probe on the board showed the devices only after a key. With the
  fix, all three board runs reported them at start.

### Removing an input device stops the keys

- **Symptom:** after any input device is removed, keys no longer reach the window
  in front. Found by reading the code, not reproduced.
- **Cause:** we clear the keyboard focus for every removed device, even if another
  keyboard or remote is still there. Adding a device does not set the focus
  again.
- **Solution:** keep the focus. libinput sends the release of every key that the
  device still held before it reports the removal, so no key stays pressed.
- **Status:** solved.
- **Proof:** test `input_device_removal_keeps_the_focus`, and five simulated
  replugs on the board, one with a key held.

### A keyboard plugged in later does nothing

- **Symptom:** only the devices that were there at start work. A restart of the
  compositor finds the new keyboard.
- **Cause:** libinput learns about new devices from the messages that udevd sends.
  The board image used BusyBox mdev, which creates the device files but sends no
  messages.
- **Solution:** use eudev in the image. Nothing to change here. Without it,
  restart the compositor with the keyboard plugged in.
- **Status:** solved.
- **Proof:** on the board with eudev, a simulated replug and a keyboard that was
  absent at start both worked without a restart.

### The Menu key does nothing in the launcher

- **Symptom:** the key reaches the launcher, but the launcher ignores it.
- **Cause:** the default keymap gives this key the name `XF86MenuKB`. The
  launcher's toolkit turns that into empty text.
- **Solution:** change the keymap so that the key is `Menu` (b9777b6).
- **Status:** solved.
- **Proof:** test `kiosk_keyboard_focus_trust_and_restart`. It fails without the
  change.

### The launcher never sees the Home key

- **Symptom:** Home does nothing while the launcher is in front.
- **Cause:** the compositor always kept Home for itself.
- **Solution:** send Home to the launcher when it is in front and has the focus.
  From an app, Home only brought the launcher to the front; see the next entry.
  A held Home is released before the focus moves (275452e).
- **Status:** solved. Not checked on the board yet.
- **Proof:** test `kiosk_two_apps_home_exit_foreground_and_keys`.

### Home from an app shows the launcher as it was left

- **Symptom:** Home from an app shows the launcher's grid, side menu or media
  controls as they were when the app started, not the launcher's Home.
- **Cause:** Home from an app only brought the launcher to the front. The key
  reached no client, so the launcher never ran its own Home action.
- **Solution:** after the switch, send the Home press to the launcher, and later
  its release, as when the launcher is in front. The app gets neither. The
  launcher's earlier screen still shows until the launcher draws its next frame.
- **Status:** solved.
- **Proof:** test `kiosk_two_apps_home_exit_foreground_and_keys` ("from app",
  "launcher behind app").

### The launcher loses the keyboard focus and gets it back for no reason

- **Symptom:** the client gets a leave and a new enter although nothing changed.
- **Cause:** each focus update cleared the focus and set it again. The kiosk smoke
  test even expected this.
- **Solution:** do nothing if the launcher already has the focus. In the smoke
  test, losing the focus is now a failure (e4fe6e0).
- **Status:** solved.
- **Proof:** `tests/smoke-host-kiosk.sh` passed (later removed with PoC mode). Its client stops with an error if
  it loses the focus.

### A key held during a focus change shows up in the next client

- **Symptom:** the next client would be told that the key is already pressed. The
  release of the M key could also get lost. Found by reading the code.
- **Cause:** smithay lists all keys that are still held when a client gets the
  focus.
- **Solution:** none yet. Only Home is handled (275452e).
- **Status:** open.

### Only a few keys reach apps

- **Symptom:** volume, mute, power, media keys (play/pause and others), numbers
  and letters do nothing. No app receives them.
- **Cause:** `keysym_for_evdev_key` in
  `crates/albox-compositor-core/src/input.rs` maps only Up, Down, Left, Right,
  Enter, Back (Escape), Menu and M. The compositor drops every other key. It
  handles only Home and the recovery chord itself.
- **Solution:** none yet. The plan is one key table in the compositor with two
  groups. System keys (Home, volume, mute, power) are never seen by apps. App
  keys (media keys, numbers, letters) go to the focused app. Volume goes to an
  audio service that does not exist yet.
- **Status:** open.

## Start, stop and clients

### The compositor does not start as a normal user: EGL display error

- **Symptom:** it exits with an EGL display error. Mesa reports "Permission
  denied" for `/dev/dri/renderD128`.
- **Cause:** seatd opens the display and input devices for us, but Mesa opens the
  GPU node by itself. Only root could open that node.
- **Solution:** give the compositor's user access to `/dev/dri` through a group and
  a device rule. This is done in the system image, not here. Do not run the
  compositor as root.
- **Status:** solved.

### The compositor does not start: `XDG_RUNTIME_DIR`

- **Symptom:** `BOARD_DRM_FATAL wayland socket: Environment variable
  XDG_RUNTIME_DIR is not set or invalid`.
- **Cause:** the service that started it did not set the variable.
- **Solution:** set it to a directory that belongs to the compositor's user, with
  mode 0700. This is done in the system image.
- **Status:** solved.
- **Proof:** the compositor stays up on the board when the service starts it.

### The launcher cannot start again: `launcher_exists`

- **Symptom:** after the launcher exits, the next `create_client` request for it is
  refused.
- **Cause:** the place for the launcher became free only when the control
  connection closed.
- **Solution:** free it when the launcher's connection closes (c9c1bc2). Control
  now runs over the IPC broker bus and clients survive dispatcher/broker loss;
  the launcher slot is freed only when the launcher's Wayland socket disconnects.
- **Status:** solved.
- **Proof:** test `launcher_disconnect_frees_slot`.

### A client stays connected after we end it

- **Symptom:** the client's socket stays open after the control connection closes.
- **Cause:** the Wayland library frees an ended client only when its socket has
  another event.
- **Solution:** historically the compositor shut down its end of the socket on
  control disconnect (a39ae00). With bus-only control, control/broker disconnect
  no longer kills created clients; `control_disconnect_resets` was removed.
- **Status:** solved (superseded by bus-only control).
- **Proof:** test `list_clients_and_epoch_survive_broker_restart`.

### SIGTERM did not stop the compositor cleanly on the board

- **Symptom:** child processes and the display were not cleaned up.
- **Cause:** only the desktop backend handled the signal.
- **Solution:** one handler for both backends. It ends the child processes,
  releases the display and exits with 0 (b01d366).
- **Status:** solved.
- **Proof:** the tests in `bins/albox-compositor/tests/shutdown.rs`, and board runs
  with SIGTERM and SIGINT.

## Build and CI

### The normal build and tests skip the board code

- **Symptom:** `cargo test` and CI pass although `drm.rs` or `udev.rs` does not
  compile.
- **Cause:** this code needs the `drm` feature, which is off by default. It needs C
  libraries that CI did not install.
- **Solution:** CI now installs the `-dev` libraries on `ubuntu-24.04` and
  clippy-checks `--no-default-features --features drm` for `albox-compositor`
  and `albox-compositor-core`. `cargo test` still runs default features only.
  Keep logic that needs tests in `albox-compositor-core`. See [ci.md](ci.md).
- **Status:** solved.
- **Proof:** `cargo +1.98.1 clippy -p albox-compositor -p albox-compositor-core --no-default-features --features drm --all-targets --locked -- -D warnings` in CI.

### The first CI runs failed

- **Symptom:** clippy failed, and then the build could not find `xkbcommon`.
- **Cause:** CI used the newest stable Rust at the time, and its clippy reported
  `drain_collect`. The CI machine also had no `libxkbcommon-dev`.
- **Solution:** fix the code (4fd32fc) and install the package (9b57675). CI now
  pins Rust `1.98.1`, so new clippy errors arrive only when the pin is bumped.
- **Status:** solved.
- **Proof:** CI passes on 9b57675.

### clippy fails with the `host` feature

- **Symptom:** `cargo clippy --features host -- -D warnings` stops at
  `Option::is_none_or` in `launcher.rs`.
- **Cause:** we declare Rust 1.80.1, and this function came with 1.82. CI does not
  build this feature, so it does not notice.
- **Solution:** `launcher.rs` was replaced by `config.rs` with PoC mode removed,
  and the `is_none_or` call is gone.
- **Status:** solved.
- **Proof:** `cargo clippy --workspace --all-targets --locked --features host -- -D warnings`.

### CI fails with "items after a test module"

- **Symptom:** CI fails at the clippy step, although the code did not change.
- **Cause:** CI used the newest stable Rust at the time. Clippy in Rust 1.101
  rejects a test module that is not at the end of its file, and `flip_tests` was
  in the middle of `state.rs`.
- **Solution:** move `flip_tests` to the end of the file. Keep test modules last.
  CI now pins Rust `1.98.1`.
- **Status:** solved.
- **Proof:** the three CI commands pass with Rust 1.101.

### `host` feature fails to compile in `winit.rs`

- **Symptom:** `cargo check --locked -p albox-compositor --features host` fails
  with `E0277` (`ShellElement: From<WaylandSurfaceRenderElement<GlesRenderer>>`).
- **Cause:** `3fc3d97d` wrapped `WaylandSurfaceRenderElement` in `SurfaceElement`
  for direct scanout without updating `winit.rs`.
- **Solution:** wrap each rendered element with
  `SurfaceElement { inner, opaque: false }` in `winit.rs`.
- **Status:** solved.
- **Proof:** `cargo check --locked -p albox-compositor --features host`.

## Tests

### The kiosk tests fail together without `XDG_RUNTIME_DIR`

- **Symptom:** most tests in `kiosk_smoke.rs` panic when the runtime directory is
  prepared. Each of them passes when it runs alone.
- **Cause:** all tests of one process share one fallback directory, and the first
  test that ends removes it for the others.
- **Solution:** none yet. Set `XDG_RUNTIME_DIR` to a new private directory before
  `cargo test`.
- **Status:** open.
- **Proof:** 37 of 42 tests failed without the variable, and all passed with it.

### `launcher_disconnect_frees_slot` fails at random

- **Symptom:** the test sometimes fails, mostly when it runs on one CPU.
- **Cause:** the test expected to see the launcher connected, but connect and
  disconnect could both be handled in one step, and the second client could
  close before the last check.
- **Solution:** wait explicitly for `trusted_identity().is_some()` before dropping
  the launcher fd, wait for `trusted_identity().is_none()` before recreating
  `"launcher-again"`, and keep the second fd open until after the final assert.
- **Status:** solved.
- **Proof:** 200/200 runs passed under `taskset -c 0`.

### The kiosk smoke test does not prove the Back key

- **Symptom:** `tests/smoke-host-kiosk.sh` passes even if key 1 (Back) never
  arrives.
- **Cause:** it searches for `CLIENT_KEY_PRESSED 1`. That text is also part of the
  lines for keys 102, 103, 105, 106, 108 and 139. The script also does not check
  that Home is released.
- **Solution:** `tests/smoke-host-kiosk.sh` was deleted when PoC mode and the
  public socket were removed.
- **Status:** solved.

### Test clients saw every key twice

- **Symptom:** one key press was recorded two times.
- **Cause:** the test client created two keyboards on the same seat.
- **Solution:** create one keyboard only (e4fe6e0, 275452e).
- **Status:** solved.

### The desktop smoke test hangs inside Xwayland

- **Symptom:** `tests/smoke-host.sh` times out and the compositor window shows no
  frame. Seen only before e4fe6e0.
- **Cause:** Likely: the graphics driver waits for the outer display, here
  Xwayland. The process was blocked in the driver's X11 code.
- **Solution:** `tests/smoke-host.sh` was deleted when PoC mode and the public
  socket were removed, and later restored to launch `xdg-client` via `create-client-run`
  over the control socket.
- **Status:** solved.

### The board smoke test cannot pass

- **Symptom:** `tests/board/smoke-drm.sh` would stop with `no-trusted-client`, even
  if the picture is correct. Found by reading the code, not run.
- **Cause:** the script waits for log text that we do not print.
  `BOARD_CLIENT_TRUSTED` was removed in 7d9d781. `BOARD_DRM_FLIP_QUEUED kind=`
  never existed, because the line has `id=<n>` before `kind=`. With only the first
  one corrected, the script would stop with
  `no-first-client-content-flip-complete`.
- **Solution:** none yet. Wait for a line that we do print, and correct the three
  flip patterns. Then also wait for a higher flip id after the second picture:
  since d789314 there is no extra flip that raises it. `ALBOX_BOARD_CLIENT` was
  also removed with PoC mode, so repairing it requires a control-socket peer to
  create a `launcher` fd.
- **Status:** open.
