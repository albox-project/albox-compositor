//! Managed mode on the host backend: `[control]` means no public Wayland socket.
#![cfg(feature = "host")]

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_albox-compositor");

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
    fn getuid() -> u32;
}

/// PUBLIC_SOCKET_OFF: the managed compositor listens on the control socket only.
#[test]
fn public_socket_off() {
    let dir = std::env::temp_dir().join(format!("albox-managed-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let runtime = dir.join("run");
    fs::create_dir_all(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    let control = dir.join("control.sock");
    let config = dir.join("compositor.toml");
    fs::write(
        &config,
        format!(
            "[control]\nsocket = \"{}\"\nuid = {}\n\n[public_socket]\nenabled = false\n",
            control.display(),
            unsafe { getuid() }
        ),
    )
    .unwrap();
    // Headless host mode still opens a winit window, so it needs a display.
    let Ok(display) = std::env::var("DISPLAY") else {
        eprintln!("PUBLIC_SOCKET_OFF skipped: no DISPLAY (sysroot/CI runs it under Xvfb)");
        return;
    };
    let mut child = Command::new(BIN)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("ALBOX_COMPOSITOR_CONFIG", &config)
        .env("ALBOX_HEADLESS_HOST", "1")
        .env("DISPLAY", display)
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut marker = None;
    while let Some(Ok(line)) = lines.next() {
        if line.starts_with("MANAGED_MODE") {
            marker = Some(line);
            break;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !control.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let sockets: Vec<_> = fs::read_dir(&runtime)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_socket()))
        .collect();
    let control_is_socket = fs::symlink_metadata(&control).is_ok_and(|m| m.file_type().is_socket());
    unsafe { kill(child.id() as i32, 15) };
    let status = child.wait().unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(marker.is_some_and(|m| m.contains("public_socket=off")));
    assert!(control_is_socket, "control socket missing");
    assert!(sockets.is_empty(), "wayland socket exists: {sockets:?}");
    assert_eq!(status.code(), Some(0));
    println!("PUBLIC_SOCKET_OFF PASS");
}
