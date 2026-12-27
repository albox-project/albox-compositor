# Managed-mode control socket

Implemented in `bins/albox-compositor/src/control.rs`; backend wiring is a later row.

- Socket: `/run/albox-compositor/control.sock` (directory 0750 when created here, socket 0600).
  The path and the allowed uid are `ControlConfig` fields, so tests use a temp dir.
- Only a peer whose `SO_PEERCRED` uid equals the configured control uid is accepted.
  Any other peer is closed with no event. One control connection at a time.
- On accept the compositor sends event `ready{epoch}`. The epoch is chosen once per
  compositor start; a reconnect in the same process sees the same value.
- Request `mint_client{label, kind}`: `label` is 1-64 bytes of `[A-Za-z0-9._-]`,
  `kind` is `launcher` or `app`. The reply carries exactly one fd: one end of a
  socketpair whose other end is a labelled Wayland client. Only `launcher` gets kiosk
  focus, and only one launcher may exist; a second gets error `launcher_exists`.
  Duplicate live labels (including across kinds) get `duplicate_label`. Bad input gets
  `bad_request`, an unknown op `unknown_op`.
- Request `activate_app{label}` accepts only the exact label of one live minted app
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
  (none mapped, error screen, host focus lost) no client gets Home. Physical M
  (evdev 50)
  goes only to a focused launcher. D-pad, Enter and Back go to the focused foreground window.
  `CONTROL_APP_FOCUS label=<id>` denotes a real seat transition;
  `CONTROL_APP_PRESENTED label=<id>` denotes the first successful submitted
  frame containing that activation, not a mint or a frame callback.
- When the control connection closes, every minted client is disconnected, the
  launcher slot is freed, and the compositor waits for control again.
- `show_error{reason}` shows a full-screen plain error drawn by the compositor itself (no
  client needed; embedded 5x7 bitmap font). The reason is escaped to printable ASCII
  (`\xNN` for other bytes, backslash doubled) and capped at 200 bytes. While it is up no
  client surface is drawn or given frame callbacks and keyboard focus is dropped.
  `clear_error` removes it and restores the mapped foreground focus. The error survives a control
  disconnect; the dispatcher clears it. A non-string reason gets `bad_request`.
- In kiosk mode only the selected mapped app is drawn above the mapped trusted
  launcher; Home from an app hides it, restores launcher-only display and then sends
  Home to the launcher. Without labels
  (PoC mode) nothing changes.

Host tests print `CONTROL_READY_EPOCH PASS`, `MANAGED_LABEL_DENY PASS` and
`CONTROL_DISCONNECT_RESETS PASS`, `ERROR_SCREEN_NO_CLIENT PASS` and
`LAUNCHER_LABEL_FOCUS PASS` (`cargo test --workspace --locked -- --nocapture`).
The foreign-uid case configures a control uid that differs from the test's own uid.

## Recovery chord

`[recovery]` (optional keys `chord`, `stop_flag`) arms a reserved key chord. It is on by
default in managed mode (`[control]`) and off in PoC mode unless `[recovery]` is present.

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
