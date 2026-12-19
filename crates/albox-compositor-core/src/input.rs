use smithay::backend::input::KeyState;
use smithay::input::keyboard::{keysyms, FilterResult, XkbConfig};
use smithay::input::{Seat, SeatState};
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::utils::SERIAL_COUNTER;

use crate::state::AlboxState;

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
    if let Some(recovery) = state.recovery.as_mut() {
        match recovery.feed(code, key_state == KeyState::Pressed) {
            Feed::Pass => {}
            Feed::Consumed => return true,
            Feed::Trigger => {
                recovery.write_stop_flag();
                state.stop_requested = true;
                return true;
            }
        }
    }
    if code == EVDEV_HOME {
        if key_state == KeyState::Released {
            return true;
        }
        state.select_launcher();
        return true;
    }
    if !is_routed_key(code)
        || !state.keyboard_focus_is_foreground()
        || (code == EVDEV_M && !state.keyboard_focus_is_launcher())
    {
        return false;
    }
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
    fn xkb_remote_codes_map_to_routed_evdev_codes() {
        assert_eq!(xkb_to_evdev(111), Some(EVDEV_UP));
        assert_eq!(xkb_to_evdev(36), Some(EVDEV_ENTER));
        assert_eq!(xkb_to_evdev(9), Some(EVDEV_BACK));
        assert_eq!(xkb_to_evdev(3), None);
        assert!(is_routed_key(xkb_to_evdev(111).unwrap()));
        assert_eq!(xkb_to_evdev(111).unwrap() + 8, 111);
    }
}
