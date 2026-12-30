# Managed-mode control over the IPC broker bus

Implemented in `bins/albox-compositor/src/control.rs` and wired into both the host and DRM backends.

- No `control.sock` is created. The compositor connects to the IPC broker bus
  (`[control] bus`, default `/run/albox/ipc-broker.sock`) as
  `com.albox.system.compositor`, verifying the broker listener uid against
  `[control] broker_uid` (optional; defaults to reading
  `/etc/albox-ipc-broker/broker-uid` owned by uid `0`).
- Only `com.albox.system.dispatcher` may call control operations (enforced by
  both the broker ACL and the compositor's `from == Some(DISPATCHER_ID)` check).
  Any other caller receives `permission_denied`.
- Request `list_clients{}` returns `{ epoch, clients: [{ label, kind }] }` after
  pruning disconnected clients. The `epoch` is chosen once per compositor start;
  broker restarts within the same process see the same value.
- Request `create_client{label, kind}`: `label` is 1-64 bytes of `[A-Za-z0-9._-]`,
  `kind` is `launcher` or `app`. The reply carries exactly one fd: one end of a
  socketpair whose other end is a labelled Wayland client. Only `launcher` gets kiosk
  focus, and only one launcher may exist; a second gets error `launcher_exists`.
  Duplicate live labels (including across kinds) get `duplicate_label`. Bad input gets
  `bad_request`, an unknown op `unknown_op`.
- Request `activate_app{label}` accepts only the exact label of one live created app
  with one configured, buffer-mapped xdg toplevel. An unavailable,
  launcher or ambiguous label gets `app_unavailable` without changing focus.
  For a live app without a mapped window the reply is also ok. It then means
  accepted, not shown yet: the app comes to the front when its first window
  appears, if that is within 30 seconds. A newer `activate_app`, Home, or the end
  of the app or launcher cancels it. If the app has two toplevels at that moment,
  the request is dropped.
  Home always ends at the launcher. When an app is in front, Home first
  brings the launcher to the front and gives it the keyboard focus, then sends it
  the press; the release follows. The app gets neither. With no launcher to focus
  (none mapped, host focus lost) no client gets Home. Physical M
  (evdev 50)
  goes only to a focused launcher. D-pad, Enter and Back go to the focused foreground window.
  `CONTROL_APP_FOCUS label=<id>` denotes a real seat transition;
  `CONTROL_APP_PRESENTED label=<id>` denotes the first successful submitted
  frame containing that activation, not client creation or a frame callback.
- Broker disconnect/restart and dispatcher disconnect close **zero** Wayland
  clients and never free the launcher slot. Clients are pruned only when their
  own Wayland socket disconnects.
- When no client is mapped, only the backend clear colour is shown: solid black on DRM
  (`CLEAR_ONLY`) and dark purple on winit.
- In kiosk mode only the selected mapped app is drawn above the mapped trusted
  launcher; Home from an app hides it, restores launcher-only display and then sends
  Home to the launcher.

Host unit tests run against an in-process `albox_ipc::broker::Broker`
(`cargo test --workspace --locked`).

## Recovery chord

`[recovery]` (optional keys `chord`, `stop_flag`) arms a reserved key chord. It is always on by default.

- `chord` default `ctrl+alt+shift+backspace`: any of `ctrl`, `alt`, `shift` plus exactly one
  key (`backspace`, `esc`, `delete`, `home`, `menu`, `enter` or `key<evdev code>` for a
  remote key). The held modifiers must match exactly; a missing or extra modifier or a
  different key does nothing. A bad chord is a config error.
- The chord key press and release are consumed by the compositor and never reach a client.
- On the chord the compositor writes `stop_flag` (default `/run/albox/stop`; the directory
  must exist and be writable by the compositor user) and then takes the same clean shutdown
  as SIGTERM. A write failure is logged (`RECOVERY_STOP_FLAG_FAILED`) and shutdown still
  proceeds. The init wrapper must not respawn while the flag exists.

Host tests print `RECOVERY_CHORD_STOPS PASS` and `RECOVERY_CHORD_NEAR_MISS PASS`.
