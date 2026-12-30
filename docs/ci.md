# CI

`.github/workflows/ci.yml` runs on every push and pull request, on Rust `1.98.1`
with the cargo cache:

1. `cargo +1.98.1 fmt --check`
2. `cargo +1.98.1 clippy --workspace --all-targets --locked -- -D warnings`
3. `cargo +1.98.1 clippy -p albox-compositor -p albox-compositor-core --no-default-features --features drm --all-targets --locked -- -D warnings`
4. `cargo +1.98.1 test --workspace --locked` (default features only)

Run the same four commands locally before pushing.

## Not in CI

The `drm` feature is clippy-checked in CI, so `drm.rs` and `udev.rs` compile
errors are caught, but `drm` tests are **not** executed. The `host` (winit)
feature is not built in CI.

## Dependency fetch

`albox-ipc` comes from crates.io like the other dependencies, pinned by
`Cargo.lock`, so CI needs no access to its repository.

Actions are pinned by tag. `COMPOSITOR_CI_GREEN` is recorded by the manager
after the first green run.
