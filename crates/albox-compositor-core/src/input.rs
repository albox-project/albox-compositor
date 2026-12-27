use smithay::backend::input::KeyState;
use smithay::input::keyboard::{keysyms, xkb, FilterResult, XkbConfig};
use smithay::input::{Seat, SeatState};
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::utils::SERIAL_COUNTER;

use albox_ipc::debuglog::debug_line;

use crate::state::{AlboxState, DEBUG_LOG_NAME};

pub struct AlboxSeat {
    pub seat: Seat<AlboxState>,
}

impl AlboxSeat {
    pub fn new(dh: &DisplayHandle, seat_state: &mut SeatState<AlboxState>) -> Self {
        let mut seat = seat_state.new_wl_seat(dh, "albox-seat-0");
        let keyboard = seat
            .add_keyboard(XkbConfig::default(), 500, 30)
            .expect("xkbcommon keyboard");
        keyboard.change_repeat_info(0, 0);
        Self { seat }
    }

    pub fn keyboard(&self) -> smithay::input::keyboard::KeyboardHandle<AlboxState> {
        self.seat.get_keyboard().expect("albox keyboard")
    }
}

fn patch_menu_key_in_keymap(keymap: &str, key_name: &str) -> Result<String, String> {
    let symbols_start = keymap
        .find("xkb_symbols")
        .ok_or_else(|| "missing xkb_symbols section".to_string())?;
    let section_end = keymap[symbols_start..]
        .find("\n};")
        .map(|offset| symbols_start + offset)
        .ok_or_else(|| "missing closing brace for xkb_symbols section".to_string())?;
    let patch = format!("\n\treplace key <{key_name}> {{ [ Menu ] }};");
    let mut patched = String::with_capacity(keymap.len() + patch.len());
    patched.push_str(&keymap[..section_end]);
    patched.push_str(&patch);
    patched.push_str(&keymap[section_end..]);
    Ok(patched)
}

/// Replaces the XKB mapping for evdev KEY_MENU (139) with keysym Menu (0xff67)
/// so clients receive Menu while wl_keyboard.key continues emitting raw 139.
pub fn install_menu_keymap(state: &mut AlboxState) {
    let result = (|| -> Result<(), String> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let base = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            "",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| "failed to compile base XKB keymap".to_string())?;
        let key_name = base
            .key_get_name((EVDEV_MENU + 8).into())
            .ok_or_else(|| format!("missing key name for xkb keycode {}", EVDEV_MENU + 8))?;
        let keymap_str = base.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let patched = patch_menu_key_in_keymap(&keymap_str, key_name)?;
        let keyboard = state.seat.keyboard();
        keyboard
            .set_keymap_from_string(state, patched)
            .map_err(|err| format!("set_keymap_from_string failed: {err:?}"))
    })();
    if let Err(reason) = result {
        eprintln!("MENU_KEYMAP_OVERRIDE_FAILED reason={reason}");
    }
}

pub const EVDEV_UP: u32 = 103;
pub const EVDEV_DOWN: u32 = 108;
pub const EVDEV_LEFT: u32 = 105;
pub const EVDEV_RIGHT: u32 = 106;
pub const EVDEV_ENTER: u32 = 28;
pub const EVDEV_BACK: u32 = 1;
pub const EVDEV_MENU: u32 = 139;
pub const EVDEV_HOME: u32 = 102;
pub const EVDEV_M: u32 = 50;

pub fn keysym_for_evdev_key(code: u32) -> u32 {
    match code {
        EVDEV_UP => keysyms::KEY_Up,
        EVDEV_DOWN => keysyms::KEY_Down,
        EVDEV_LEFT => keysyms::KEY_Left,
        EVDEV_RIGHT => keysyms::KEY_Right,
        EVDEV_ENTER => keysyms::KEY_Return,
        EVDEV_BACK => keysyms::KEY_Escape,
        EVDEV_MENU => keysyms::KEY_Menu,
        EVDEV_M => keysyms::KEY_m,
        _ => keysyms::KEY_NoSymbol,
    }
}

pub fn is_routed_key(code: u32) -> bool {
    keysym_for_evdev_key(code) != keysyms::KEY_NoSymbol
}

pub fn dispatch_evdev_key(
    state: &mut AlboxState,
    code: u32,
    key_state: KeyState,
    time_msec: u32,
) -> bool {
    let (consumed, why) = route_evdev_key(state, code, key_state, time_msec);
    let state = &*state;
    debug_line(DEBUG_LOG_NAME, "COMPOSITOR_KEY_ROUTE", |out| {
        format_key_route(
            out,
            code,
            key_state == KeyState::Pressed,
            state.focus_kind(),
            why,
        );
    });
    consumed
}

/// Append the ` evdev= state= focus= why=` fields of a key-route line.
fn format_key_route(out: &mut String, evdev: u32, pressed: bool, focus: &str, why: &str) {
    use std::fmt::Write;
    let key_state = if pressed { "press" } else { "release" };
    let _ = write!(
        out,
        " evdev={evdev} state={key_state} focus={focus} why={why}"
    );
}

fn route_evdev_key(
    state: &mut AlboxState,
    code: u32,
    key_state: KeyState,
    time_msec: u32,
) -> (bool, &'static str) {
    if let Some(recovery) = state.recovery.as_mut() {
        match recovery.feed(code, key_state == KeyState::Pressed) {
            Feed::Pass => {}
            Feed::Consumed => return (true, "recovery_consumed"),
            Feed::Trigger => {
                recovery.write_stop_flag();
                state.stop_requested = true;
                return (true, "recovery_trigger");
            }
        }
    }
    if code == EVDEV_HOME {
        if key_state == KeyState::Released {
            if release_forwarded_home(state, Some(time_msec)) {
                return (true, "forwarded");
            }
            return (true, "home_release");
        }
        state.cancel_pending_activation();
        // Home always ends at the launcher: when an app (or nothing) is in front,
        // bring the launcher forward first, then give it the press as if it had
        // been in front. The app gets neither the press nor the release.
        let switched = !launcher_in_front(state);
        if switched {
            state.select_launcher();
            if !launcher_in_front(state) {
                return (true, "home");
            }
        }
        state.home_forwarded = Some(time_msec);
        forward_key(state, code, key_state, time_msec);
        return (
            true,
            if switched {
                "home_forwarded"
            } else {
                "forwarded"
            },
        );
    }
    if !is_routed_key(code) {
        return (false, "unrouted_key");
    }
    if !state.keyboard_focus_is_foreground() {
        return (false, "no_foreground_focus");
    }
    if code == EVDEV_M && !state.keyboard_focus_is_launcher() {
        return (false, "menu_not_launcher");
    }
    forward_key(state, code, key_state, time_msec);
    (true, "forwarded")
}

fn forward_key(state: &mut AlboxState, code: u32, key_state: KeyState, time_msec: u32) {
    let keyboard = state.seat.keyboard();
    let serial = SERIAL_COUNTER.next_serial();
    keyboard.input::<(), _>(
        state,
        (code + 8).into(),
        key_state,
        serial,
        time_msec,
        |_, _, _| FilterResult::Forward,
    );
}

/// The launcher has the keyboard focus and is the window in front.
fn launcher_in_front(state: &AlboxState) -> bool {
    state.keyboard_focus_is_launcher() && state.keyboard_focus_is_foreground()
}

/// Releases a Home press that the launcher received, at `time_msec` or else at the
/// press time. Returns false if there is none. Focus is not rechecked: callers may
/// already have changed it.
pub(crate) fn release_forwarded_home(state: &mut AlboxState, time_msec: Option<u32>) -> bool {
    let Some(pressed_at) = state.home_forwarded.take() else {
        return false;
    };
    let time_msec = time_msec.unwrap_or(pressed_at);
    forward_key(state, EVDEV_HOME, KeyState::Released, time_msec);
    true
}

pub const DEFAULT_STOP_FLAG: &str = "/run/albox/stop";
pub const DEFAULT_CHORD: &str = "ctrl+alt+shift+backspace";
const MOD_CTRL: u8 = 1;
const MOD_ALT: u8 = 2;
const MOD_SHIFT: u8 = 4;

fn modifier_bit(code: u32) -> u8 {
    match code {
        29 | 97 => MOD_CTRL,
        56 | 100 => MOD_ALT,
        42 | 54 => MOD_SHIFT,
        _ => 0,
    }
}

/// A reserved key chord: an exact set of modifiers plus one evdev key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chord {
    mods: u8,
    key: u32,
}

impl Chord {
    /// Parses `ctrl+alt+shift+<key>`; `<key>` is `backspace`, `esc`, `delete`, `home`,
    /// `menu`, `enter` or `key<evdev code>` (for remote keys). Exactly one key.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (mut mods, mut key) = (0u8, None);
        for part in text.split('+').map(|p| p.trim().to_ascii_lowercase()) {
            let bit = match part.as_str() {
                "ctrl" => MOD_CTRL,
                "alt" => MOD_ALT,
                "shift" => MOD_SHIFT,
                _ => 0,
            };
            if bit != 0 {
                if mods & bit != 0 {
                    return Err(format!("chord {text:?}: repeated modifier {part:?}"));
                }
                mods |= bit;
                continue;
            }
            let code = match part.as_str() {
                "backspace" => 14,
                "esc" => EVDEV_BACK,
                "delete" => 111,
                "home" => EVDEV_HOME,
                "menu" => EVDEV_MENU,
                "enter" => EVDEV_ENTER,
                other => other
                    .strip_prefix("key")
                    .and_then(|n| n.parse::<u32>().ok())
                    .filter(|n| *n != 0 && modifier_bit(*n) == 0)
                    .ok_or_else(|| format!("chord {text:?}: unknown key {part:?}"))?,
            };
            if key.replace(code).is_some() {
                return Err(format!("chord {text:?}: more than one key"));
            }
        }
        key.map(|key| Self { mods, key })
            .ok_or_else(|| format!("chord {text:?}: no key"))
    }
}

pub enum Feed {
    Pass,
    Consumed,
    Trigger,
}

/// Tracks held modifiers and recognises the recovery chord. The chord key (press and
/// release) is consumed here and never reaches a client.
pub struct Recovery {
    chord: Chord,
    stop_flag: std::path::PathBuf,
    held: u8,
    swallow_release: bool,
}

impl Recovery {
    pub fn new(chord: Chord, stop_flag: std::path::PathBuf) -> Self {
        Self {
            chord,
            stop_flag,
            held: 0,
            swallow_release: false,
        }
    }

    pub fn feed(&mut self, code: u32, pressed: bool) -> Feed {
        let bit = modifier_bit(code);
        if bit != 0 {
            // Modifiers are tracked per kind; a second physical key of the same kind
            // releasing early is a conservative miss, not a false trigger.
            if pressed {
                self.held |= bit;
            } else {
                self.held &= !bit;
            }
            return Feed::Pass;
        }
        if code != self.chord.key {
            return Feed::Pass;
        }
        if !pressed {
            return if std::mem::take(&mut self.swallow_release) {
                Feed::Consumed
            } else {
                Feed::Pass
            };
        }
        if self.held == self.chord.mods {
            self.swallow_release = true;
            Feed::Trigger
        } else {
            Feed::Pass
        }
    }

    /// Writes the stop flag; a failure is logged and shutdown proceeds anyway.
    pub fn write_stop_flag(&self) {
        match std::fs::write(&self.stop_flag, b"recovery chord\n") {
            Ok(()) => eprintln!(
                "RECOVERY_STOP_FLAG_WRITTEN path={}",
                self.stop_flag.display()
            ),
            Err(e) => eprintln!(
                "RECOVERY_STOP_FLAG_FAILED path={} error={e}",
                self.stop_flag.display()
            ),
        }
    }
}

/// Smithay's libinput backend reports XKB keycodes (evdev + 8).
pub fn xkb_to_evdev(xkb_code: u32) -> Option<u32> {
    xkb_code.checked_sub(8)
}

#[cfg(test)]
mod xkb_tests {
    use super::*;

    #[test]
    fn format_key_route_matches_grammar() {
        let mut out = String::from("COMPOSITOR_KEY_ROUTE");
        format_key_route(&mut out, 108, true, "launcher", "forwarded");
        assert_eq!(
            out,
            "COMPOSITOR_KEY_ROUTE evdev=108 state=press focus=launcher why=forwarded"
        );
        let mut out = String::new();
        format_key_route(&mut out, 1, false, "none", "no_foreground_focus");
        assert_eq!(
            out,
            " evdev=1 state=release focus=none why=no_foreground_focus"
        );
        assert!(crate::state::flip_tests::line_grammar_ok(&format!(
            "COMPOSITOR_KEY_ROUTE{out} t_ms=5"
        )));
    }

    #[test]
    fn key_route_closure_not_called_when_log_absent() {
        let mut called = false;
        debug_line("albox-t914-absent", "COMPOSITOR_KEY_ROUTE", |_| {
            called = true
        });
        assert!(!called);
    }

    #[test]
    fn xkb_remote_codes_map_to_routed_evdev_codes() {
        assert_eq!(xkb_to_evdev(111), Some(EVDEV_UP));
        assert_eq!(xkb_to_evdev(36), Some(EVDEV_ENTER));
        assert_eq!(xkb_to_evdev(9), Some(EVDEV_BACK));
        assert_eq!(xkb_to_evdev(3), None);
        assert!(is_routed_key(xkb_to_evdev(111).unwrap()));
        assert_eq!(xkb_to_evdev(111).unwrap() + 8, 111);
    }
}
