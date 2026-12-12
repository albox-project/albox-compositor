use smithay::input::{Seat, SeatState};
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::wayland::seat::WaylandFocus;

pub struct AlboxSeat {
    pub seat: Seat<crate::state::AlboxState>,
}

impl AlboxSeat {
    pub fn new(
        dh: &DisplayHandle,
        seat_state: &mut SeatState<crate::state::AlboxState>,
    ) -> Self {
        let seat = seat_state.new_wl_seat(dh, "albox-seat-0");
        Self { seat }
    }
}

fn _assert_focus<T: WaylandFocus>() {}
