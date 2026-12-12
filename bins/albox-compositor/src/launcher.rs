//! App-start config and the launcher supervisor shared by the host and DRM backends.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use albox_compositor_core::AlboxState;
use serde::Deserialize;
use smithay::reexports::wayland_server::DisplayHandle;

pub const SOCKET_NAME: &str = "albox-compositor-0";
const DEFAULT_CONFIG: &str = "/etc/albox/compositor.toml";
const CONFIG_ENV: &str = "ALBOX_COMPOSITOR_CONFIG";
const HEALTHY_RUNTIME: Duration = Duration::from_secs(30);

/// Set by SIGTERM on the host backend; stops respawning.
pub static TERMINATE: AtomicBool = AtomicBool::new(false);

extern "C" {
    fn dup2(oldfd: i32, newfd: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}
const F_SETFD: i32 = 2;

#[derive(Debug, Clone, PartialEq)]
pub struct LauncherSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub env: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    #[serde(default)]
    apps: Vec<App>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct App {
    role: String,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    restart: Option<String>,
}

/// Parses the config text. `Ok(None)` means a valid file that names no app.
pub fn parse(text: &str) -> Result<Option<LauncherSpec>, String> {
    let file: ConfigFile = toml::from_str(text).map_err(|e| e.to_string().replace('\n', " "))?;
    let mut apps = file.apps.into_iter();
    let Some(app) = apps.next() else {
        return Ok(None);
    };
    if apps.next().is_some() {
        return Err("only one [[apps]] entry is supported".into());
    }
    if app.role != "launcher" {
        return Err(format!("unsupported role {:?} (only \"launcher\")", app.role));
    }
    if !Path::new(&app.command).is_absolute() {
        return Err(format!("command {:?} must be an absolute path", app.command));
    }
    if app.restart.as_deref().is_some_and(|r| r != "always") {
        return Err("restart must be \"always\"".into());
    }
    if let Some(key) = app
        .env
        .keys()
        .find(|k| k.is_empty() || k.contains(['=', '\0']))
    {
        return Err(format!("invalid env name {key:?}"));
    }
    Ok(Some(LauncherSpec {
        program: app.command.into(),
        args: app.args.into_iter().map(OsString::from).collect(),
        env: app.env,
    }))
}

/// Loads the config and applies the environment program override.
/// `override_vars` are tried in order; the first set one wins over the file's command.
pub fn load(override_vars: &[&str]) -> Option<LauncherSpec> {
    let path = env::var_os(CONFIG_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG));
    let file = match std::fs::read_to_string(&path) {
        Ok(text) => match parse(&text) {
            Ok(spec) => spec,
            Err(reason) => {
                eprintln!("CONFIG_INVALID path={} reason={reason}", path.display());
                None
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("CONFIG_MISSING path={}", path.display());
            None
        }
        Err(e) => {
            eprintln!("CONFIG_INVALID path={} reason={e}", path.display());
            None
        }
    };
    let override_var = override_vars.iter().find_map(|v| env::var_os(v).map(|p| (*v, p)));
    let args_var = env::var_os("ALBOX_LAUNCHER_ARGS");
    let spec = resolve(file, override_var.clone(), args_var);
    match (&spec, override_var) {
        (Some(s), Some((var, _))) => println!("LAUNCHER_CONFIG source=env:{var} program={:?}", s.program),
        (Some(s), None) => println!("LAUNCHER_CONFIG source={} program={:?}", path.display(), s.program),
        (None, _) => println!("LAUNCHER_CONFIG none"),
    }
    spec
}

fn resolve(
    file: Option<LauncherSpec>,
    override_program: Option<(&str, OsString)>,
    override_args: Option<OsString>,
) -> Option<LauncherSpec> {
    let Some((_, program)) = override_program else {
        return file;
    };
    Some(LauncherSpec {
        program,
        args: override_args
            .map(|v| v.to_string_lossy().split_whitespace().map(OsString::from).collect())
            .unwrap_or_default(),
        env: file.map(|f| f.env).unwrap_or_default(),
    })
}

/// Test-only host shortcut: trust the first public-socket client, but only when no
/// launcher is managed by the compositor.
pub fn trust_first_client(flag: bool, managed: bool, already_trusted: bool) -> bool {
    flag && !managed && !already_trusted
}

/// Delay before respawn number `failures` (0-based): 250ms doubling, capped at 5s.
pub fn backoff(failures: u32) -> Duration {
    Duration::from_millis(250u64.saturating_mul(1 << failures.min(5))).min(Duration::from_secs(5))
}

pub struct Supervisor {
    spec: Option<LauncherSpec>,
    runtime: PathBuf,
    pub child: Arc<Mutex<Option<Child>>>,
    started: Instant,
    failures: u32,
    next_spawn: Option<Instant>,
}

impl Supervisor {
    pub fn new(spec: Option<LauncherSpec>, runtime: &Path) -> Self {
        Self {
            next_spawn: spec.as_ref().map(|_| Instant::now()),
            spec,
            runtime: runtime.to_path_buf(),
            child: Arc::new(Mutex::new(None)),
            started: Instant::now(),
            failures: 0,
        }
    }

    pub fn managed(&self) -> bool {
        self.spec.is_some()
    }

    /// Detect exit/disconnect, clear trust, reap, and respawn once the backoff elapsed.
    pub fn tick(&mut self, display: &mut DisplayHandle, state: &mut AlboxState) {
        if self.spec.is_none() {
            return;
        }
        let running = self.child.lock().unwrap().is_some();
        if running {
            let exited = self
                .child
                .lock()
                .unwrap()
                .as_mut()
                .is_some_and(|c| !matches!(c.try_wait(), Ok(None)));
            if !exited && state.shell.trusted_identity().is_some() {
                return;
            }
            if state.shell.trusted_identity().is_some() {
                state.clear_launcher();
                println!("LAUNCHER_CLEARED focus={}", state.keyboard_focus_is_launcher());
            }
            reap(&self.child);
            self.schedule_retry();
        }
        if TERMINATE.load(Ordering::SeqCst) {
            return;
        }
        if self.next_spawn.is_some_and(|at| Instant::now() >= at) {
            self.next_spawn = None;
            self.started = Instant::now();
            match self.spawn(display, state) {
                Ok(child) => {
                    println!("LAUNCHER_SPAWNED pid={}", child.id());
                    *self.child.lock().unwrap() = Some(child);
                }
                Err(error) => {
                    eprintln!("LAUNCHER_SPAWN_FAILED {error}");
                    self.schedule_retry();
                }
            }
        }
    }

    fn schedule_retry(&mut self) {
        if self.started.elapsed() >= HEALTHY_RUNTIME {
            self.failures = 0;
        }
        let delay = backoff(self.failures);
        self.failures += 1;
        self.next_spawn = Some(Instant::now() + delay);
        println!("LAUNCHER_RESTART_IN ms={}", delay.as_millis());
    }

    fn spawn(&self, display: &mut DisplayHandle, state: &mut AlboxState) -> Result<Child, String> {
        let spec = self.spec.as_ref().expect("managed");
        let (client_stream, child_stream) =
            UnixStream::pair().map_err(|e| format!("socketpair: {e}"))?;
        let child_fd = OwnedFd::from(child_stream);
        let raw = child_fd.as_raw_fd();
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .envs(&spec.env)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("WAYLAND_DISPLAY", SOCKET_NAME)
            .env("WAYLAND_SOCKET", "3")
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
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
        let mut child = command.spawn().map_err(|e| format!("{:?}: {e}", spec.program))?;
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
}

/// Kill and reap the child with a bounded wait.
pub fn reap(child: &Mutex<Option<Child>>) {
    let mut guard = child.lock().unwrap();
    let Some(child) = guard.as_mut() else {
        return;
    };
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
    match status {
        Ok(status) => println!(
            "LAUNCHER_REAPED signal={} code={}",
            status.signal().unwrap_or(0),
            status.code().unwrap_or(-1)
        ),
        Err(error) => println!("LAUNCHER_REAP_FAILED {error}"),
    }
    *guard = None;
    let _ = std::io::stdout().flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
[[apps]]
role = "launcher"
command = "/usr/bin/albox-launcher"
args = ["--kiosk"]
restart = "always"
[apps.env]
ALBOX_DATA_ROOT = "/data"
"#;

    #[test]
    fn parses_launcher() {
        let spec = parse(GOOD).unwrap().unwrap();
        assert_eq!(spec.program, OsString::from("/usr/bin/albox-launcher"));
        assert_eq!(spec.args, vec![OsString::from("--kiosk")]);
        assert_eq!(spec.env["ALBOX_DATA_ROOT"], "/data");
    }

    #[test]
    fn defaults_and_empty() {
        assert_eq!(parse("").unwrap(), None);
        let spec = parse("[[apps]]\nrole=\"launcher\"\ncommand=\"/bin/x\"").unwrap().unwrap();
        assert!(spec.args.is_empty() && spec.env.is_empty());
    }

    #[test]
    fn rejects_invalid() {
        for bad in [
            "[[apps]]\nrole=\"launcher\"\ncommand=\"relative\"",
            "[[apps]]\nrole=\"shell\"\ncommand=\"/bin/x\"",
            "[[apps]]\nrole=\"launcher\"\ncommand=\"/bin/x\"\nrestart=\"never\"",
            "[[apps]]\nrole=\"launcher\"\ncommand=\"/bin/x\"\nbogus=1",
            "[[apps]]\nrole=\"launcher\"\ncommand=\"/a\"\n[[apps]]\nrole=\"launcher\"\ncommand=\"/b\"",
            "[[apps]]\nrole=\"launcher\"\ncommand=\"/a\"\n[apps.env]\n\"A=B\"=\"x\"",
            "not toml [",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn env_override_wins_and_keeps_config_env() {
        let file = parse(GOOD).unwrap();
        let spec = resolve(file.clone(), Some(("ALBOX_LAUNCHER", "/o".into())), Some("a  b".into())).unwrap();
        assert_eq!(spec.program, OsString::from("/o"));
        assert_eq!(spec.args, vec![OsString::from("a"), OsString::from("b")]);
        assert_eq!(spec.env["ALBOX_DATA_ROOT"], "/data");
        assert_eq!(resolve(file.clone(), None, None), file);
        assert!(resolve(None, Some(("ALBOX_LAUNCHER", "/o".into())), None).is_some());
        assert_eq!(resolve(None, None, None), None);
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let ms: Vec<u128> = (0..8).map(|n| backoff(n).as_millis()).collect();
        assert_eq!(ms, [250, 500, 1000, 2000, 4000, 5000, 5000, 5000]);
    }

    #[test]
    fn trust_flag_never_applies_to_managed_launcher() {
        assert!(trust_first_client(true, false, false));
        assert!(!trust_first_client(true, true, false));
        assert!(!trust_first_client(true, false, true));
        assert!(!trust_first_client(false, false, false));
    }
}
