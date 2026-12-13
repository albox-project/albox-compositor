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
  Bad input gets `bad_request`, an unknown op `unknown_op`.
- When the control connection closes, every minted client is disconnected, the
  launcher slot is freed, and the compositor waits for control again.
- `show_error{reason}` shows a full-screen plain error drawn by the compositor itself (no
  client needed; embedded 5x7 bitmap font). The reason is escaped to printable ASCII
  (`\xNN` for other bytes, backslash doubled) and capped at 200 bytes. While it is up no
  client surface is drawn or given frame callbacks and keyboard focus is dropped.
  `clear_error` removes it and restores launcher focus. The error survives a control
  disconnect; the dispatcher clears it. A non-string reason gets `bad_request`.
- In kiosk mode the launcher is the bottom layer; windows of labelled app clients are drawn
  above it. Without labels (PoC mode) nothing changes.

Host tests print `CONTROL_READY_EPOCH PASS`, `MANAGED_LABEL_DENY PASS` and
`CONTROL_DISCONNECT_RESETS PASS`, `ERROR_SCREEN_NO_CLIENT PASS` and
`LAUNCHER_LABEL_FOCUS PASS` (`cargo test --workspace --locked -- --nocapture`).
The foreign-uid case configures a control uid that differs from the test's own uid.
