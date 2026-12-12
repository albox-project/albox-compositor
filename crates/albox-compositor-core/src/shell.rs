use std::collections::HashSet;

use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as ToplevelState;
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{IsAlive, Logical, Size};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::xdg::{ToplevelStateSet, ToplevelSurface, XdgToplevelSurfaceData};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LauncherIdentity(ClientId);

impl LauncherIdentity {
    pub fn from_client_id(id: ClientId) -> Self {
        Self(id)
    }

    pub fn matches_client(&self, id: &ClientId) -> bool {
        self.0 == *id
    }

    pub fn matches_surface(&self, surface: &WlSurface) -> bool {
        surface
            .client()
            .map(|client| client.id() == self.0)
            .unwrap_or(false)
    }

    pub fn matches_toplevel(&self, toplevel: &ToplevelSurface) -> bool {
        self.matches_surface(toplevel.wl_surface())
    }
}

#[derive(Default)]
pub struct CompositorShell {
    trusted_launcher: Option<LauncherIdentity>,
    launcher_toplevels: HashSet<WlSurface>,
}

impl CompositorShell {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn trust_launcher(&mut self, identity: LauncherIdentity) {
        self.trusted_launcher = Some(identity);
        self.launcher_toplevels.clear();
    }

    pub fn clear_launcher(&mut self) {
        self.trusted_launcher = None;
        self.launcher_toplevels.clear();
    }

    pub fn trusted_identity(&self) -> Option<LauncherIdentity> {
        self.trusted_launcher.clone()
    }

    pub fn is_kiosk(&self) -> bool {
        self.trusted_launcher.is_some()
    }

    pub fn register_toplevel(&mut self, toplevel: &ToplevelSurface) -> bool {
        if self
            .trusted_launcher
            .as_ref()
            .map(|identity| identity.matches_toplevel(toplevel))
            .unwrap_or(false)
        {
            self.launcher_toplevels
                .insert(toplevel.wl_surface().clone());
            true
        } else {
            false
        }
    }

    pub fn is_launcher_surface(&self, surface: &WlSurface) -> bool {
        self.launcher_toplevels.contains(surface)
    }

    pub fn launcher_surfaces(&self) -> Vec<WlSurface> {
        self.launcher_toplevels
            .iter()
            .filter(|surface| surface.alive())
            .cloned()
            .collect()
    }

    pub fn configured_toplevel(&self, toplevels: &[ToplevelSurface]) -> Option<ToplevelSurface> {
        toplevels
            .iter()
            .find(|toplevel| {
                toplevel.alive()
                    && self.is_launcher_surface(toplevel.wl_surface())
                    && Self::surface_is_configured(toplevel.wl_surface())
            })
            .cloned()
    }

    /// Configure a kiosk toplevel fullscreen at the output's logical size.
    /// Skipped when that size is already pending, so same-size reactivation
    /// and repeated calls send nothing.
    pub fn configure_toplevel(
        &self,
        toplevel: &ToplevelSurface,
        output: Option<&WlOutput>,
        size: Size<i32, Logical>,
    ) {
        let unchanged = toplevel.with_pending_state(|state| state.size == Some(size));
        if unchanged {
            return;
        }
        toplevel.with_pending_state(|state| {
            state.size = Some(size);
            state.states = ToplevelStateSet::default();
            state.states.set(ToplevelState::Fullscreen);
            state.states.set(ToplevelState::Activated);
            state.fullscreen_output = output.cloned();
        });
        toplevel.send_pending_configure();
    }

    pub fn surface_is_configured(surface: &WlSurface) -> bool {
        with_states(surface, |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .map(|data| data.lock().unwrap().configured)
                .unwrap_or(false)
        })
    }

    #[allow(dead_code)]
    pub fn initial_configure(surface: &ToplevelSurface) {
        surface.send_configure();
    }
}
