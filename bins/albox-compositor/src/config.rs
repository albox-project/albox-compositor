//! Compositor configuration loading, signal handling, and recovery chord.

use std::env;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::control::{ControlConfig, DEFAULT_SOCKET};
use albox_compositor_core::{AlboxState, Chord, Recovery, DEFAULT_CHORD, DEFAULT_STOP_FLAG};
use serde::Deserialize;
use smithay::backend::input::KeyState;

const DEFAULT_CONFIG: &str = "/etc/albox-compositor/compositor.toml";
const CONFIG_ENV: &str = "ALBOX_COMPOSITOR_CONFIG";

/// Set by SIGTERM/SIGINT or the recovery chord on either backend; ends the main loop.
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

fn default_recovery() -> (Chord, PathBuf) {
    (
        Chord::parse(DEFAULT_CHORD).expect("valid default chord"),
        PathBuf::from(DEFAULT_STOP_FLAG),
    )
}

/// Arms the recovery chord on `state`.
pub fn arm_recovery(state: &mut AlboxState, (chord, flag): (Chord, PathBuf)) {
    state.recovery = Some(Recovery::new(chord, flag));
}

/// Routes one evdev key and turns a fired recovery chord into the clean shutdown.
pub fn dispatch_key(state: &mut AlboxState, code: u32, key_state: KeyState, time: u32) -> bool {
    let routed = albox_compositor_core::dispatch_evdev_key(state, code, key_state, time);
    if state.stop_requested {
        TERMINATE.store(true, Ordering::SeqCst);
    }
    routed
}

/// Parsed managed-mode configuration.
#[derive(Debug, PartialEq)]
pub struct Config {
    pub control: Option<ControlConfig>,
    /// Recovery chord and stop-flag path (always armed by default).
    pub recovery: (Chord, PathBuf),
}

impl Default for Config {
    fn default() -> Self {
        Self {
            control: None,
            recovery: default_recovery(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    /// Deprecated compatibility field: only an empty list (`apps = []`) is accepted.
    #[serde(default)]
    apps: Vec<toml::Value>,
    control: Option<ControlSection>,
    /// Deprecated compatibility field: only `enabled = false` with `[control]` is accepted.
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

/// Parses the config text for managed mode.
pub fn parse_config(text: &str) -> Result<Config, String> {
    let file: ConfigFile = toml::from_str(text).map_err(|e| e.to_string().replace('\n', " "))?;
    if !file.apps.is_empty() {
        return Err("[[apps]] is not supported: managed mode starts no apps".into());
    }
    if file.public_socket.as_ref().is_some_and(|p| p.enabled) {
        return Err("[public_socket] enabled=true is not supported".into());
    }
    let control = match file.control {
        Some(section) => Some(ControlConfig {
            socket: section.socket.unwrap_or_else(|| DEFAULT_SOCKET.into()),
            uid: section.uid,
        }),
        None if file.public_socket.is_some() => {
            return Err("[public_socket] is only valid together with [control]".into());
        }
        None => None,
    };
    let recovery = match file.recovery {
        Some(section) => (
            Chord::parse(section.chord.as_deref().unwrap_or(DEFAULT_CHORD))?,
            section
                .stop_flag
                .unwrap_or_else(|| DEFAULT_STOP_FLAG.into()),
        ),
        None => default_recovery(),
    };
    Ok(Config { control, recovery })
}

/// Why the config could not be used; the marker line is already printed.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    Missing,
    Invalid,
}

/// Loads the compositor config.
/// An explicit `ALBOX_COMPOSITOR_CONFIG` that is missing or unreadable, or any invalid
/// file, is fatal; an absent default file uses `Config::default()`.
pub fn load() -> Result<Config, ConfigError> {
    let explicit = env::var_os(CONFIG_ENV);
    let path = explicit
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG));
    let config = match std::fs::read_to_string(&path) {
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
    if let Some(control) = &config.control {
        println!(
            "CONTROL_CONFIG socket={} uid={}",
            control.socket.display(),
            control.uid
        );
    } else {
        println!("CONTROL_CONFIG none: no client can connect");
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            assert!(parse_config(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn recovery_config_is_managed_default_or_explicit() {
        assert_eq!(parse_config("").unwrap(), Config::default());
        assert_eq!(
            parse_config("").unwrap().recovery.1,
            PathBuf::from(DEFAULT_STOP_FLAG)
        );
        let managed = parse_config("[control]\nuid=1").unwrap().recovery;
        assert_eq!(managed.1, PathBuf::from(DEFAULT_STOP_FLAG));
        let explicit =
            parse_config("[recovery]\nchord=\"ctrl+alt+shift+key116\"\nstop_flag=\"/t/s\"")
                .unwrap()
                .recovery;
        assert_eq!(explicit.1, PathBuf::from("/t/s"));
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
            (Chord::parse("ctrl+alt+shift+esc").unwrap(), flag.clone()),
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
    fn control_section_selects_managed_mode() {
        let config =
            parse_config("[control]\nuid = 990\n[public_socket]\nenabled = false\n").unwrap();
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
    fn managed_mode_rejects_apps_and_public_socket() {
        for text in [
            "[[apps]]\ncommand = \"/bin/true\"\n",
            "[public_socket]\nenabled = true\n",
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
    fn loads_image_session_config_shape() {
        let text = "\
[control]
socket = \"/run/albox-compositor/control.sock\"
uid = 1501

[public_socket]
enabled = false

[recovery]
stop_flag = \"/run/albox/stop\"
";
        let config = parse_config(text).unwrap();
        assert_eq!(
            config.control,
            Some(ControlConfig {
                socket: PathBuf::from("/run/albox-compositor/control.sock"),
                uid: 1501,
            })
        );
        assert_eq!(config.recovery.1, PathBuf::from("/run/albox/stop"));
    }

    #[test]
    fn loads_image_default_apps_empty_config() {
        let text = "\
# Default albox-compositor config: starts no apps; the launcher is dispatched via albox-dispatcher.
apps = []
";
        assert_eq!(parse_config(text).unwrap(), Config::default());
    }
}
