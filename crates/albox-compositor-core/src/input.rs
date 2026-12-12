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

pub fn keysym_for_evdev_key(code: u32) -> u32 {
    match code {
        EVDEV_UP => keysyms::KEY_Up,
        EVDEV_DOWN => keysyms::KEY_Down,
        EVDEV_LEFT => keysyms::KEY_Left,
        EVDEV_RIGHT => keysyms::KEY_Right,
        EVDEV_ENTER => keysyms::KEY_Return,
        EVDEV_BACK => keysyms::KEY_Escape,
        EVDEV_MENU => keysyms::KEY_Menu,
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
    if code == EVDEV_HOME {
        if key_state == KeyState::Released {
            return true;
        }
        state.sync_launcher_focus();
        return true;
    }
    if !is_routed_key(code) || !state.keyboard_focus_is_launcher() {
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
