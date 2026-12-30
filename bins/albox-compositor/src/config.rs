//! Compositor configuration loading, signal handling, and recovery chord.

use std::env;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::control::{ControlConfig, DEFAULT_BUS};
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
    pub control: ControlConfig,
    /// Recovery chord and stop-flag path (always armed by default).
    pub recovery: (Chord, PathBuf),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    control: Option<ControlSection>,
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
    bus: Option<PathBuf>,
    broker_uid: Option<u32>,
}

/// Parses the config text for managed mode.
pub fn parse_config(text: &str) -> Result<Config, String> {
    let file: ConfigFile = toml::from_str(text).map_err(|e| e.to_string().replace('\n', " "))?;
    let section = file
        .control
        .ok_or_else(|| "[control] is required".to_string())?;
    let control = ControlConfig {
        bus: section.bus.unwrap_or_else(|| DEFAULT_BUS.into()),
        broker_uid: section.broker_uid,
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
/// A missing, unreadable, or invalid config file is fatal.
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
            return Err(ConfigError::Missing);
        }
        Err(e) => {
            eprintln!("CONFIG_INVALID path={} reason={e}", path.display());
            return Err(ConfigError::Invalid);
        }
    };
    match config.control.broker_uid {
        Some(uid) => println!(
            "CONTROL_CONFIG bus={} broker_uid={uid}",
            config.control.bus.display()
        ),
        None => println!(
            "CONTROL_CONFIG bus={} broker_uid=file",
            config.control.bus.display()
        ),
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
        let missing = parse_config("").unwrap_err();
        assert!(missing.contains("[control] is required"), "{missing}");
        let managed = parse_config("[control]").unwrap().recovery;
        assert_eq!(managed.1, PathBuf::from(DEFAULT_STOP_FLAG));
        let explicit = parse_config(
            "[control]\n[recovery]\nchord=\"ctrl+alt+shift+key116\"\nstop_flag=\"/t/s\"",
        )
        .unwrap()
        .recovery;
        assert_eq!(explicit.1, PathBuf::from("/t/s"));
        let bogus_chord = parse_config("[control]\n[recovery]\nchord = \"bogus\"").unwrap_err();
        assert!(!bogus_chord.contains("[control]"), "{bogus_chord}");
        assert!(parse_config("[control]\n[recovery]\nx=1").is_err());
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
        let config = parse_config("[control]\n").unwrap();
        assert_eq!(
            config.control,
            ControlConfig {
                bus: DEFAULT_BUS.into(),
                broker_uid: None,
            }
        );
        let config = parse_config("[control]\nbus = \"/tmp/b.sock\"\nbroker_uid = 990\n").unwrap();
        assert_eq!(
            config.control,
            ControlConfig {
                bus: PathBuf::from("/tmp/b.sock"),
                broker_uid: Some(990),
            }
        );
    }

    #[test]
    fn managed_mode_rejects_apps_and_public_socket() {
        for (text, needle) in [
            ("apps = []\n", "apps"),
            ("[control]\napps = []\n", "apps"),
            ("[[apps]]\ncommand = \"/bin/true\"\n", "apps"),
            ("[control]\n[[apps]]\ncommand = \"/bin/true\"\n", "apps"),
            ("[public_socket]\nenabled = true\n", "public_socket"),
            ("[public_socket]\nenabled = false\n", "public_socket"),
            (
                "[control]\n[public_socket]\nenabled = true\n",
                "public_socket",
            ),
            (
                "[control]\n[public_socket]\nenabled = false\n",
                "public_socket",
            ),
            ("", "[control]"),
            ("[recovery]\nstop_flag = \"/t/s\"\n", "[control]"),
            ("[control]\nsocket = \"/tmp/c.sock\"\n", "socket"),
            ("[control]\nuid = 1\n", "uid"),
            ("[control]\nbogus = 2\n", "bogus"),
        ] {
            let err = parse_config(text).unwrap_err();
            assert!(
                err.contains(needle),
                "expected {needle:?} in {err:?} for {text:?}"
            );
        }
    }

    #[test]
    fn loads_image_session_config_shape() {
        let text = "\
[control]
bus = \"/run/albox/ipc-broker.sock\"

[recovery]
stop_flag = \"/run/albox/stop\"
";
        let config = parse_config(text).unwrap();
        assert_eq!(
            config.control,
            ControlConfig {
                bus: PathBuf::from("/run/albox/ipc-broker.sock"),
                broker_uid: None,
            }
        );
        assert_eq!(config.recovery.1, PathBuf::from("/run/albox/stop"));
    }
}
