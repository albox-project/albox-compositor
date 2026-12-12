use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::xdg::{ToplevelSurface, XdgToplevelSurfaceData};

pub struct CompositorShell;

impl CompositorShell {
    pub fn surface_is_configured(surface: &WlSurface) -> bool {
        with_states(surface, |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .map(|data| data.lock().unwrap().configured)
                .unwrap_or(false)
        })
    }

    pub fn initial_configure(surface: &ToplevelSurface) {
        surface.send_configure();
    }
}
