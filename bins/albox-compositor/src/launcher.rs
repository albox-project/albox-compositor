//! App-start config and the launcher supervisor shared by the host and DRM backends.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::control::{ControlConfig, DEFAULT_SOCKET};
use albox_compositor_core::{AlboxState, Chord, Recovery, DEFAULT_CHORD, DEFAULT_STOP_FLAG};
use serde::Deserialize;
use smithay::backend::input::KeyState;
use smithay::reexports::wayland_server::DisplayHandle;

pub const SOCKET_NAME: &str = "albox-compositor-0";
const DEFAULT_CONFIG: &str = "/etc/albox-compositor/compositor.toml";
const CONFIG_ENV: &str = "ALBOX_COMPOSITOR_CONFIG";
const HEALTHY_RUNTIME: Duration = Duration::from_secs(30);

/// Set by SIGTERM/SIGINT on either backend; stops respawning and ends the main loop.
pub static TERMINATE: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: i32) {
    TERMINATE.store(true, Ordering::SeqCst);
}

/// Routes SIGTERM and SIGINT to `TERMINATE` (async-signal-safe: one atomic store).
pub fn install_signal_handlers() {
    extern "C" {
        fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
    }
    unsafe {
        signal(2, on_signal);
        signal(15, on_signal);
    }
}

/// Arms the recovery chord on `state` when the config asks for it.
pub fn arm_recovery(state: &mut AlboxState, recovery: Option<(Chord, PathBuf)>) {
    state.recovery = recovery.map(|(chord, flag)| Recovery::new(chord, flag));
}

/// Routes one evdev key and turns a fired recovery chord into the clean shutdown.
pub fn dispatch_key(state: &mut AlboxState, code: u32, key_state: KeyState, time: u32) -> bool {
    let routed = albox_compositor_core::dispatch_evdev_key(state, code, key_state, time);
    if state.stop_requested {
        TERMINATE.store(true, Ordering::SeqCst);
    }
    routed
}

extern "C" {
    fn dup2(oldfd: i32, newfd: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}
const F_SETFD: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    #[default]
    Always,
    Never,
    OnFailure,
}

/// One program to start. Entry 0 of the config is the kiosk app (fd-3 trusted client);
/// later entries are helpers that connect over the public socket and are never trusted.
#[derive(Debug, Clone, PartialEq)]
pub struct AppSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub env: BTreeMap<String, String>,
    pub restart: RestartPolicy,
}

/// What the config file asks of the compositor: the apps it starts itself (PoC mode),
/// or, with `[control]`, managed mode: no apps, no public socket, clients minted by the
/// one trusted control peer.
#[derive(Debug, Default, PartialEq)]
pub struct Config {
    pub apps: Vec<AppSpec>,
    pub control: Option<ControlConfig>,
    /// Recovery chord and stop-flag path: on in managed mode, or when `[recovery]` is set.
    pub recovery: Option<(Chord, PathBuf)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    #[serde(default)]
    apps: Vec<App>,
    control: Option<ControlSection>,
    public_socket: Option<PublicSocket>,
    recovery: Option<RecoverySection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoverySection {
    chord: Option<String>,
    stop_flag: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlSection {
    socket: Option<PathBuf>,
    uid: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicSocket {
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct App {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    restart: RestartPolicy,
}

/// Parses the config text: the ordered app list (zero or more entries) and the optional
/// managed-mode `[control]` section.
pub fn parse_config(text: &str) -> Result<Config, String> {
    let file: ConfigFile = toml::from_str(text).map_err(|e| e.to_string().replace('\n', " "))?;
    let control = match file.control {
        Some(section) => {
            if !file.apps.is_empty() {
                return Err(
                    "[[apps]] cannot be combined with [control]: managed mode starts no apps"
                        .into(),
                );
            }
            if file.public_socket.is_some_and(|p| p.enabled) {
                return Err(
                    "[public_socket] enabled=true cannot be combined with [control]".into(),
                );
            }
            Some(ControlConfig {
                socket: section.socket.unwrap_or_else(|| DEFAULT_SOCKET.into()),
                uid: section.uid,
            })
        }
        None if file.public_socket.is_some() => {
            return Err("[public_socket] is only valid together with [control]".into());
        }
        None => None,
    };
    let recovery = match (&control, file.recovery) {
        (None, None) => None,
        (_, section) => {
            let section = section.unwrap_or(RecoverySection {
                chord: None,
                stop_flag: None,
            });
            Some((
                Chord::parse(section.chord.as_deref().unwrap_or(DEFAULT_CHORD))?,
                section
                    .stop_flag
                    .unwrap_or_else(|| DEFAULT_STOP_FLAG.into()),
            ))
        }
    };
    let apps = file
        .apps
        .into_iter()
        .map(|app| {
            if !Path::new(&app.command).is_absolute() {
                return Err(format!(
                    "command {:?} must be an absolute path",
                    app.command
                ));
            }
            if let Some(key) = app
                .env
                .keys()
                .find(|k| k.is_empty() || k.contains(['=', '\0']))
            {
                return Err(format!("invalid env name {key:?}"));
            }
            Ok(AppSpec {
                program: app.command.into(),
                args: app.args.into_iter().map(OsString::from).collect(),
                env: app.env,
                restart: app.restart,
            })
        })
        .collect::<Result<_, String>>()?;
    Ok(Config {
        apps,
        control,
        recovery,
    })
}

/// The app list of a PoC-mode config.
#[cfg(test)]
pub fn parse(text: &str) -> Result<Vec<AppSpec>, String> {
    parse_config(text).map(|config| config.apps)
}

/// Why the config could not be used; the marker line is already printed.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    Missing,
    Invalid,
}

/// Loads the config and applies the environment program override to entry 0.
/// `override_vars` are tried in order; the first set one wins over entry 0's command.
/// An explicit `ALBOX_COMPOSITOR_CONFIG` that is missing or unreadable, or any invalid
/// file, is fatal; only an absent default file runs app-less.
pub fn load(override_vars: &[&str]) -> Result<Config, ConfigError> {
    let explicit = env::var_os(CONFIG_ENV);
    let path = explicit
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG));
    let file = match std::fs::read_to_string(&path) {
        Ok(text) => parse_config(&text).map_err(|reason| {
            eprintln!("CONFIG_INVALID path={} reason={reason}", path.display());
            ConfigError::Invalid
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("CONFIG_MISSING path={}", path.display());
            if explicit.is_some() {
                return Err(ConfigError::Missing);
            }
            Config::default()
        }
        Err(e) => {
            eprintln!("CONFIG_INVALID path={} reason={e}", path.display());
            return Err(ConfigError::Invalid);
        }
    };
    if let Some(control) = file.control {
        // Managed mode starts nothing itself, so a program override has nothing to replace.
        if let Some(var) = override_vars.iter().find(|v| env::var_os(v).is_some()) {
            eprintln!("MANAGED_OVERRIDE_IGNORED var={var}");
        }
        println!(
            "CONTROL_CONFIG socket={} uid={}",
            control.socket.display(),
            control.uid
        );
        return Ok(Config {
            apps: Vec::new(),
            control: Some(control),
            recovery: file.recovery,
        });
    }
    let override_var = override_vars
        .iter()
        .find_map(|v| env::var_os(v).map(|p| (*v, p)));
    let source = match &override_var {
        Some((var, _)) => format!("env:{var}"),
        None => path.display().to_string(),
    };
    let apps = resolve(
        file.apps,
        override_var.map(|(_, p)| p),
        env::var_os("ALBOX_LAUNCHER_ARGS"),
    );
    if apps.is_empty() {
        println!("LAUNCHER_CONFIG none");
    }
    for (index, app) in apps.iter().enumerate() {
        println!(
            "LAUNCHER_CONFIG source={source} index={index} program={:?}",
            app.program
        );
    }
    Ok(Config {
        apps,
        control: None,
        recovery: file.recovery,
    })
}

/// An override replaces only entry 0's program and args (creating entry 0 when the file
/// has none); entry 0's env/restart and entries 1.. stay as configured.
fn resolve(
    mut apps: Vec<AppSpec>,
    program: Option<OsString>,
    args: Option<OsString>,
) -> Vec<AppSpec> {
    let Some(program) = program else {
        return apps;
    };
    let args = args
        .map(|v| {
            v.to_string_lossy()
                .split_whitespace()
                .map(OsString::from)
                .collect()
        })
        .unwrap_or_default();
    match apps.first_mut() {
        Some(first) => {
            first.program = program;
            first.args = args;
        }
        None => apps.push(AppSpec {
            program,
            args,
            env: BTreeMap::new(),
            restart: RestartPolicy::Always,
        }),
    }
    apps
}

/// Test-only host shortcut: trust the first public-socket client, but only when no
/// app is managed by the compositor.
#[cfg(feature = "host")]
pub fn trust_first_client(flag: bool, managed: bool, already_trusted: bool) -> bool {
    flag && !managed && !already_trusted
}

/// Delay before respawn number `failures` (0-based): 250ms doubling, capped at 5s.
pub fn backoff(failures: u32) -> Duration {
    Duration::from_millis(250u64.saturating_mul(1 << failures.min(5))).min(Duration::from_secs(5))
}

/// Whether the restart policy respawns after a termination (`failed`: non-clean exit,
/// spawn failure or kiosk disconnect).
fn should_restart(policy: RestartPolicy, failed: bool) -> bool {
    match policy {
        RestartPolicy::Always => true,
        RestartPolicy::Never => false,
        RestartPolicy::OnFailure => failed,
    }
}

/// A child slot.
#[derive(Clone)]
pub struct Handle {
    index: usize,
    program: String,
    child: Arc<Mutex<Option<Child>>>,
}

struct Entry {
    spec: AppSpec,
    handle: Handle,
    started: Instant,
    failures: u32,
    next_spawn: Option<Instant>,
}

pub struct Supervisor {
    entries: Vec<Entry>,
    runtime: PathBuf,
}

impl Supervisor {
    pub fn new(specs: Vec<AppSpec>, runtime: &Path) -> Self {
        let entries = specs
            .into_iter()
            .enumerate()
            .map(|(index, spec)| Entry {
                handle: Handle {
                    index,
                    program: spec.program.to_string_lossy().into_owned(),
                    child: Arc::new(Mutex::new(None)),
                },
                spec,
                started: Instant::now(),
                failures: 0,
                next_spawn: Some(Instant::now()),
            })
            .collect();
        Self {
            entries,
            runtime: runtime.to_path_buf(),
        }
    }

    #[cfg(feature = "host")]
    pub fn managed(&self) -> bool {
        !self.entries.is_empty()
    }

    /// Kill and reap every child (shutdown), in config order.
    pub fn reap_all(&self) {
        for entry in &self.entries {
            reap(&entry.handle);
        }
    }

    /// Per entry, in config order: detect exit/disconnect, reap, then apply the restart
    /// policy and respawn once the backoff elapsed. One entry never affects another.
    pub fn tick(&mut self, display: &mut DisplayHandle, state: &mut AlboxState) {
        for index in 0..self.entries.len() {
            self.tick_entry(index, display, state);
        }
    }

    fn tick_entry(&mut self, index: usize, display: &mut DisplayHandle, state: &mut AlboxState) {
        let kiosk = index == 0;
        let entry = &mut self.entries[index];
        if entry.handle.child.lock().unwrap().is_some() {
            let exited = entry
                .handle
                .child
                .lock()
                .unwrap()
                .as_mut()
                .is_some_and(|c| !matches!(c.try_wait(), Ok(None)));
            // The kiosk app is alive only while its fd-3 client stays trusted.
            let disconnected = kiosk && state.shell.trusted_identity().is_none();
            if !exited && !disconnected {
                return;
            }
            if kiosk && state.shell.trusted_identity().is_some() {
                state.clear_launcher();
                println!(
                    "LAUNCHER_CLEARED focus={}",
                    state.keyboard_focus_is_launcher()
                );
            }
            let status = reap(&entry.handle);
            let failed = !exited || status.is_none_or(|s| !s.success());
            if exited {
                println!(
                    "APP_EXITED index={index} program={} status={}",
                    entry.handle.program,
                    status.map_or("unknown".into(), describe)
                );
            } else {
                eprintln!(
                    "APP_DISCONNECTED index={index} program={}",
                    entry.handle.program
                );
            }
            entry.next_spawn = should_restart(entry.spec.restart, failed).then(|| entry.schedule());
        }
        if TERMINATE.load(Ordering::SeqCst) {
            return;
        }
        if entry.next_spawn.is_some_and(|at| Instant::now() >= at) {
            entry.next_spawn = None;
            entry.started = Instant::now();
            match spawn(entry, &self.runtime, kiosk, display, state) {
                Ok(child) => {
                    let pid = child.id();
                    if kiosk {
                        println!(
                            "LAUNCHER_SPAWNED pid={pid} index=0 program={}",
                            entry.handle.program
                        );
                    } else {
                        println!(
                            "APP_SPAWNED index={index} program={} pid={pid}",
                            entry.handle.program
                        );
                    }
                    *entry.handle.child.lock().unwrap() = Some(child);
                }
                Err(reason) => {
                    eprintln!(
                        "APP_SPAWN_FAILED index={index} program={} reason={reason}",
                        entry.handle.program
                    );
                    entry.next_spawn =
                        should_restart(entry.spec.restart, true).then(|| entry.schedule());
                }
            }
        }
    }
}

impl Entry {
    /// Counts a failure, logs and returns the next spawn time.
    fn schedule(&mut self) -> Instant {
        if self.started.elapsed() >= HEALTHY_RUNTIME {
            self.failures = 0;
        }
        let delay = backoff(self.failures);
        self.failures += 1;
        if self.handle.index == 0 {
            println!(
                "LAUNCHER_RESTART_IN ms={} index=0 program={}",
                delay.as_millis(),
                self.handle.program
            );
        } else {
            println!(
                "APP_RESTART_IN index={} program={} ms={}",
                self.handle.index,
                self.handle.program,
                delay.as_millis()
            );
        }
        Instant::now() + delay
    }
}

fn describe(status: ExitStatus) -> String {
    match status.signal() {
        Some(signal) => format!("signal:{signal}"),
        None => format!("code:{}", status.code().unwrap_or(-1)),
    }
}

/// Starts one app. The kiosk entry gets a socketpair as fd 3 (`WAYLAND_SOCKET`) and its
/// client is trusted; helpers connect over the public socket and are never trusted.
fn spawn(
    entry: &Entry,
    runtime: &Path,
    kiosk: bool,
    display: &mut DisplayHandle,
    state: &mut AlboxState,
) -> Result<Child, String> {
    let spec = &entry.spec;
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .envs(&spec.env)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("WAYLAND_DISPLAY", SOCKET_NAME)
        .env_remove("WAYLAND_SOCKET")
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if !kiosk {
        return command
            .spawn()
            .map_err(|e| format!("{:?}: {e}", spec.program));
    }
    let (client_stream, child_stream) =
        UnixStream::pair().map_err(|e| format!("socketpair: {e}"))?;
    let child_fd = OwnedFd::from(child_stream);
    let raw = child_fd.as_raw_fd();
    command.env("WAYLAND_SOCKET", "3");
    unsafe {
        command.pre_exec(move || {
            let ok = if raw == 3 {
                fcntl(3, F_SETFD, 0) >= 0
            } else {
                dup2(raw, 3) >= 0
            };
            if ok {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("{:?}: {e}", spec.program))?;
    drop(child_fd);
    match display.insert_client(client_stream, Arc::new(state.client_state())) {
        Ok(client) => {
            state.trust_launcher(client.id());
            Ok(child)
        }
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(format!("insert client: {e}"))
        }
    }
}

/// Kill and reap the child with a bounded wait; returns its exit status.
pub fn reap(handle: &Handle) -> Option<ExitStatus> {
    let mut guard = handle.child.lock().unwrap();
    let child = guard.as_mut()?;
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_millis(500);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                break child.wait();
            }
        }
    };
    let result = status.as_ref().ok().copied();
    match status {
        Ok(status) if handle.index == 0 => println!(
            "LAUNCHER_REAPED signal={} code={} index=0 program={}",
            status.signal().unwrap_or(0),
            status.code().unwrap_or(-1),
            handle.program
        ),
        Ok(status) => println!(
            "APP_REAPED index={} program={} status={}",
            handle.index,
            handle.program,
            describe(status)
        ),
        Err(error) => println!(
            "APP_REAP_FAILED index={} program={} reason={error}",
            handle.index, handle.program
        ),
    }
    *guard = None;
    let _ = std::io::stdout().flush();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
[[apps]]
command = "/usr/bin/albox-launcher"
args = ["--kiosk"]
restart = "always"
[apps.env]
ALBOX_DATA_ROOT = "/data"

[[apps]]
command = "/usr/bin/helper"
restart = "on-failure"

[[apps]]
command = "/usr/bin/once"
restart = "never"
"#;

    #[test]
    fn parses_ordered_apps() {
        let apps = parse(GOOD).unwrap();
        assert_eq!(apps.len(), 3);
        assert_eq!(apps[0].program, OsString::from("/usr/bin/albox-launcher"));
        assert_eq!(apps[0].args, vec![OsString::from("--kiosk")]);
        assert_eq!(apps[0].env["ALBOX_DATA_ROOT"], "/data");
        let policies: Vec<_> = apps.iter().map(|a| a.restart).collect();
        assert_eq!(
            policies,
            [
                RestartPolicy::Always,
                RestartPolicy::OnFailure,
                RestartPolicy::Never
            ]
        );
    }

    #[test]
    fn defaults_and_empty() {
        assert!(parse("").unwrap().is_empty());
        let apps = parse("[[apps]]\ncommand=\"/bin/x\"").unwrap();
        assert!(apps[0].args.is_empty() && apps[0].env.is_empty());
        assert_eq!(apps[0].restart, RestartPolicy::Always);
    }

    #[test]
    fn rejects_invalid() {
        for bad in [
            "[[apps]]\ncommand=\"relative\"",
            "[[apps]]\nrole=\"launcher\"\ncommand=\"/bin/x\"",
            "[[apps]]\ncommand=\"/bin/x\"\nrestart=\"sometimes\"",
            "[[apps]]\ncommand=\"/bin/x\"\nbogus=1",
            "[[apps]]\ncommand=\"/a\"\n[[apps]]\ncommand=\"rel\"",
            "[[apps]]\ncommand=\"/a\"\n[apps.env]\n\"A=B\"=\"x\"",
            "not toml [",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn env_override_changes_only_entry_zero() {
        let file = parse(GOOD).unwrap();
        let apps = resolve(file.clone(), Some("/o".into()), Some("a  b".into()));
        assert_eq!(apps[0].program, OsString::from("/o"));
        assert_eq!(apps[0].args, vec![OsString::from("a"), OsString::from("b")]);
        assert_eq!(apps[0].env["ALBOX_DATA_ROOT"], "/data");
        assert_eq!(apps[1..], file[1..]);
        assert_eq!(resolve(file.clone(), None, None), file);
        assert_eq!(resolve(Vec::new(), Some("/o".into()), None).len(), 1);
        assert!(resolve(Vec::new(), None, None).is_empty());
    }

    #[test]
    fn recovery_config_is_managed_default_or_explicit() {
        assert_eq!(parse_config("").unwrap().recovery, None);
        let managed = parse_config("[control]\nuid=1").unwrap().recovery.unwrap();
        assert_eq!(managed.1, PathBuf::from(DEFAULT_STOP_FLAG));
        let poc = parse_config("[recovery]\nchord=\"ctrl+alt+shift+key116\"\nstop_flag=\"/t/s\"")
            .unwrap()
            .recovery
            .unwrap();
        assert_eq!(poc.1, PathBuf::from("/t/s"));
        assert!(parse_config("[recovery]\nchord=\"bogus\"").is_err());
        assert!(parse_config("[recovery]\nx=1").is_err());
    }

    #[test]
    fn dispatch_key_turns_fired_chord_into_terminate() {
        use albox_compositor_core::SharedState;
        use smithay::reexports::wayland_server::Display;
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join("stop");
        let display: Display<AlboxState> = Display::new().unwrap();
        let mut state = AlboxState::new(&display.handle(), SharedState::new());
        arm_recovery(
            &mut state,
            Some((Chord::parse("ctrl+alt+shift+esc").unwrap(), flag.clone())),
        );
        TERMINATE.store(false, Ordering::SeqCst);
        // Near miss (no shift): nothing fires.
        for code in [29, 56, 1] {
            dispatch_key(&mut state, code, KeyState::Pressed, 0);
        }
        assert!(!TERMINATE.load(Ordering::SeqCst));
        assert!(!flag.exists());
        dispatch_key(&mut state, 1, KeyState::Released, 0);
        // Full chord: terminate requested and flag written.
        for code in [42, 1] {
            dispatch_key(&mut state, code, KeyState::Pressed, 0);
        }
        assert!(TERMINATE.load(Ordering::SeqCst));
        assert!(flag.exists());
        TERMINATE.store(false, Ordering::SeqCst);
    }

    #[test]
    fn restart_policy_decisions() {
        assert!(should_restart(RestartPolicy::Always, false));
        assert!(should_restart(RestartPolicy::Always, true));
        assert!(!should_restart(RestartPolicy::Never, true));
        assert!(should_restart(RestartPolicy::OnFailure, true));
        assert!(!should_restart(RestartPolicy::OnFailure, false));
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let ms: Vec<u128> = (0..8).map(|n| backoff(n).as_millis()).collect();
        assert_eq!(ms, [250, 500, 1000, 2000, 4000, 5000, 5000, 5000]);
    }

    #[cfg(feature = "host")]
    #[test]
    fn control_section_selects_managed_mode() {
        let config =
            parse_config("[control]\nuid = 990\n[public_socket]\nenabled = false\n").unwrap();
        assert!(config.apps.is_empty());
        assert_eq!(
            config.control,
            Some(ControlConfig {
                socket: DEFAULT_SOCKET.into(),
                uid: 990
            })
        );
        let config = parse_config("[control]\nuid = 1\nsocket = \"/tmp/c.sock\"\n").unwrap();
        assert_eq!(config.control.unwrap().socket, PathBuf::from("/tmp/c.sock"));
    }

    #[test]
    fn poc_config_has_no_control() {
        assert_eq!(parse_config("").unwrap(), Config::default());
        let config = parse_config("[[apps]]\ncommand = \"/bin/true\"\n").unwrap();
        assert_eq!(config.apps.len(), 1);
        assert!(config.control.is_none());
    }

    #[test]
    fn managed_mode_rejects_apps_and_public_socket() {
        for text in [
            "[control]\nuid = 1\n[[apps]]\ncommand = \"/bin/true\"\n",
            "[control]\nuid = 1\n[public_socket]\nenabled = true\n",
            "[public_socket]\nenabled = false\n",
            "[control]\n",
            "[control]\nuid = 1\nbogus = 2\n",
        ] {
            assert!(parse_config(text).is_err(), "{text}");
        }
    }

    #[test]
    fn trust_flag_never_applies_to_managed_launcher() {
        assert!(trust_first_client(true, false, false));
        assert!(!trust_first_client(true, true, false));
        assert!(!trust_first_client(true, false, true));
        assert!(!trust_first_client(false, false, false));
    }
}
