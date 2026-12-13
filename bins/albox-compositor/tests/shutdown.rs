//! Process-lifecycle tests against the real host binary: signal shutdown, config exit
//! status and `--version`.
#![cfg(feature = "host")]

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_albox-compositor");

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Kills the process (and any Xvfb) even when an assertion panics.
struct Reaper(Vec<Child>);
impl Drop for Reaper {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("albox-shutdown-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        Self(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

/// A private Xvfb for the winit backend (the parent session's runtime dir is replaced,
/// so a parent Wayland socket would not be found anyway).
fn display(reaper: &mut Reaper, dir: &Path, slot: u32) -> Option<String> {
    let num = 600 + (std::process::id() % 100) * 4 + slot;
    let name = format!(":{num}");
    let xvfb = Command::new("Xvfb")
        .args([&name, "-screen", "0", "320x240x24", "-nolisten", "tcp"])
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    reaper.0.push(xvfb);
    let socket = format!("/tmp/.X11-unix/X{num}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !Path::new(&socket).exists() {
        if Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Some(name)
}

struct Run {
    child: Child,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Run {
    fn start(dir: &Path, config: &Path, x: &str) -> Run {
        let runtime = dir.join("run");
        fs::create_dir_all(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let mut command = Command::new(BIN);
        command
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("ALBOX_COMPOSITOR_CONFIG", config)
            .env("ALBOX_HEADLESS_HOST", "1")
            .env_remove("WAYLAND_SOCKET")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.env("DISPLAY", x).env_remove("WAYLAND_DISPLAY");
        let mut child = command.spawn().unwrap();
        let (tx, lines) = mpsc::channel();
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        for stream in [
            Box::new(out) as Box<dyn std::io::Read + Send>,
            Box::new(err),
        ] {
            let tx = tx.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let _ = tx.send(line);
                }
            });
        }
        Run {
            child,
            lines,
            seen: Vec::new(),
        }
    }

    fn wait_for(&mut self, marker: &str, secs: u64) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if self.seen.iter().any(|l| l.contains(marker)) {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            match self.lines.recv_timeout(left) {
                Ok(line) => self.seen.push(line),
                Err(_) => return false,
            }
        }
    }

    fn exit(&mut self, secs: u64) -> Option<ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                while let Ok(line) = self.lines.recv_timeout(Duration::from_millis(200)) {
                    self.seen.push(line);
                }
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    fn log(&self) -> String {
        self.seen.join("\n")
    }
}

fn pids(log: &[String], marker: &str) -> Vec<i32> {
    log.iter()
        .filter(|l| l.contains(marker))
        .filter_map(|l| {
            l.split("pid=")
                .nth(1)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .collect()
}

fn alive(pid: i32) -> bool {
    unsafe {
        kill(pid, 0) == 0
            && !fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| s.contains(") Z"))
    }
}

fn shutdown_case(signal: i32, tag: &str, slot: u32) {
    let scratch = Scratch::new(tag);
    let mut reaper = Reaper(Vec::new());
    let Some(x) = display(&mut reaper, &scratch.0, slot) else {
        panic!("no display and Xvfb unavailable");
    };
    let app = script(&scratch.0, "app.sh", "exec sleep 600");
    let config = scratch.0.join("compositor.toml");
    fs::write(
        &config,
        format!(
            "[[apps]]\ncommand = \"{0}\"\nrestart = \"always\"\n\n[[apps]]\ncommand = \"{0}\"\nrestart = \"always\"\n",
            app.display()
        ),
    )
    .unwrap();
    let mut run = Run::start(&scratch.0, &config, &x);
    assert!(
        run.wait_for("LAUNCHER_SPAWNED", 20),
        "no LAUNCHER_SPAWNED:\n{}",
        run.log()
    );
    assert!(
        run.wait_for("APP_SPAWNED", 20),
        "no APP_SPAWNED:\n{}",
        run.log()
    );
    let children: Vec<i32> = pids(&run.seen, "SPAWNED");
    assert_eq!(children.len(), 2, "{}", run.log());
    assert!(unsafe { kill(run.child.id() as i32, signal) } == 0);
    let status = run.exit(10);
    let status = status.unwrap_or_else(|| panic!("no exit after signal {signal}:\n{}", run.log()));
    assert_eq!(status.code(), Some(0), "{}", run.log());
    assert!(
        run.seen.iter().any(|l| l.contains("LAUNCHER_REAPED")),
        "{}",
        run.log()
    );
    assert!(
        run.seen.iter().any(|l| l.contains("APP_REAPED")),
        "{}",
        run.log()
    );
    for pid in children {
        assert!(!alive(pid), "child {pid} still alive");
    }
}

#[test]
fn sigterm_reaps_every_app_and_exits_zero() {
    shutdown_case(15, "term", 0);
}

#[test]
fn sigint_reaps_every_app_and_exits_zero() {
    shutdown_case(2, "int", 1);
}

fn config_fatal(tag: &str, content: Option<&str>, marker: &str) {
    let scratch = Scratch::new(tag);
    let config = scratch.0.join("compositor.toml");
    if let Some(text) = content {
        fs::write(&config, text).unwrap();
    }
    // No display, no seat: config is checked before any backend resource is touched.
    let output = Command::new(BIN)
        .env("ALBOX_COMPOSITOR_CONFIG", &config)
        .env("XDG_RUNTIME_DIR", &scratch.0)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "{text}");
    assert!(text.contains(marker), "{text}");
    assert!(
        !text.contains("BOARD_DRM_FATAL") && !text.contains("panicked"),
        "{text}"
    );
}

#[test]
fn explicit_invalid_config_exits_three() {
    config_fatal("invalid", Some("this is [not toml\n"), "CONFIG_INVALID");
}

#[test]
fn explicit_missing_config_exits_three() {
    config_fatal("missing", None, "CONFIG_MISSING");
}

#[test]
fn version_prints_without_a_backend() {
    let output = Command::new(BIN)
        .arg("--version")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let line = String::from_utf8_lossy(&output.stdout);
    let want = match option_env!("ALBOX_GIT_HASH")
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        Some(hash) => format!("albox-compositor {} {hash}\n", env!("CARGO_PKG_VERSION")),
        None => format!("albox-compositor {} unknown\n", env!("CARGO_PKG_VERSION")),
    };
    assert_eq!(line, want);
}
