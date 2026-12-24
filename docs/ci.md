# CI

`.github/workflows/ci.yml` runs on every push and pull request, on stable Rust
with the cargo cache:

1. `cargo fmt --check`
2. `cargo clippy --workspace --all-targets --locked -- -D warnings`
3. `cargo test --workspace --locked` (default features only)

Run the same three commands locally before pushing.

## Not in CI

The board feature set (DRM, gbm, EGL, udev, libinput, libseat) is **not** built
in CI. It needs the target C libraries, which no pinned container here
provides; the Yocto sysroot builds it. The `host` (winit) feature is not built
either. CI therefore proves the default-feature code only.

## Dependency fetch

`albox-ipc` comes from crates.io like the other dependencies, pinned by
`Cargo.lock`, so CI needs no access to its repository.

Actions are pinned by tag. `COMPOSITOR_CI_GREEN` is recorded by the manager
after the first green run.
