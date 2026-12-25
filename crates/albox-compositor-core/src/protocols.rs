use std::sync::{Arc, Mutex};

use smithay::delegate_compositor;
#[cfg(feature = "drm")]
use smithay::delegate_dmabuf;
use smithay::delegate_output;
use smithay::delegate_seat;
use smithay::delegate_shm;
use smithay::delegate_xdg_shell;
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::{wl_seat::WlSeat, wl_surface::WlSurface};
use smithay::reexports::wayland_server::Client;
use smithay::utils::Serial;
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    with_surface_tree_downward, CompositorClientState, CompositorHandler, CompositorState,
    SurfaceAttributes, TraversalAction,
};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
};
use smithay::wayland::shm::{ShmHandler, ShmState};

use crate::state::AlboxState;

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    pub disconnects: Arc<Mutex<Vec<ClientId>>>,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, client_id: ClientId, _reason: DisconnectReason) {
        self.disconnects.lock().unwrap().push(client_id);
    }
}

impl BufferHandler for AlboxState {
    fn buffer_destroyed(
        &mut self,
        _buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    ) {
        self.record_event("buffer_destroyed");
    }
}

impl CompositorHandler for AlboxState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().unwrap().compositor_state
    }

    /// A destroyed surface is unmapped, whatever its role was.
    fn destroyed(&mut self, surface: &WlSurface) {
        self.unmap_surface(surface);
    }

    fn commit(&mut self, surface: &WlSurface) {
        self.gate.mark_dirty();
        // `None`: this commit attached nothing, so the surface keeps its buffer and
        // its state. Read before the handler below takes the assignment.
        let attached = smithay::wayland::compositor::with_states(surface, |states| {
            states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .buffer
                .as_ref()
                .map(|buffer| {
                    matches!(
                        buffer,
                        smithay::wayland::compositor::BufferAssignment::NewBuffer(_)
                    )
                })
        });
        match attached {
            Some(true) if !self.mapped.contains(surface) => {
                self.mapped.push(surface.clone());
                if self.surface_is_trusted_launcher(surface) {
                    self.shared.record("launcher_buffer_mapped");
                    println!("LAUNCHER_BUFFER_MAPPED");
                }
                self.complete_pending_activation(surface);
                self.focus_foreground();
            }
            Some(false) => self.unmap_surface(surface),
            _ => {}
        }
        if attached.is_some() {
            let pixel = crate::state::sample_surface_pixel(surface);
            self.sample_pixel = pixel;
            self.record_launcher_sample(surface, pixel);
        }
        // Read the buffer type before the handler below takes the buffer.
        if self.pacing.debug_on() {
            let dmabuf = smithay::wayland::compositor::with_states(surface, |states| {
                let mut attributes = states.cached_state.get::<SurfaceAttributes>();
                match attributes.current().buffer.as_ref() {
                    Some(smithay::wayland::compositor::BufferAssignment::NewBuffer(buffer)) => {
                        Some(matches!(
                            smithay::backend::renderer::buffer_type(buffer),
                            Some(smithay::backend::renderer::BufferType::Dma)
                        ))
                    }
                    _ => None,
                }
            });
            if let Some(dmabuf) = dmabuf {
                self.pacing.on_commit(std::time::Instant::now(), dmabuf);
            }
        }
        smithay::backend::renderer::utils::on_commit_buffer_handler::<Self>(surface);
        self.record_event("commit");
    }
}

impl ShmHandler for AlboxState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl XdgShellHandler for AlboxState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        self.record_event("new_toplevel");
        // A buffer from before the role does not make the new window mapped.
        self.unmap_surface(surface.wl_surface());
        if self.register_toplevel(&surface) {
            self.shared.record("launcher_toplevel");
            println!("LAUNCHER_TOPLEVEL");
        }
        if self.is_kiosk_window(surface.wl_surface()) {
            self.configure_windows();
        } else {
            surface.send_configure();
        }
    }

    /// A window without its role is unmapped, even if the client keeps the surface.
    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.unmap_surface(surface.wl_surface());
    }

    fn ack_configure(
        &mut self,
        surface: WlSurface,
        _configure: smithay::wayland::shell::xdg::Configure,
    ) {
        if self.shell.is_launcher_surface(&surface)
            && crate::shell::CompositorShell::surface_is_configured(&surface)
        {
            self.sync_launcher_focus();
        }
    }

    fn new_popup(&mut self, _surface: PopupSurface, _positioner: PositionerState) {}

    fn grab(&mut self, _surface: PopupSurface, _seat: WlSeat, _serial: Serial) {}

    fn reposition_request(
        &mut self,
        _surface: PopupSurface,
        _positioner: PositionerState,
        _token: u32,
    ) {
    }
}

impl SeatHandler for AlboxState {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, _seat: &Seat<Self>, _focused: Option<&WlSurface>) {}
    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        _image: smithay::input::pointer::CursorImageStatus,
    ) {
    }
}

impl smithay::wayland::output::OutputHandler for AlboxState {}

pub fn send_frames_surface_tree(surface: &WlSurface, time: u32) -> usize {
    let mut sent = 0usize;
    with_surface_tree_downward(
        surface,
        (),
        |_, _, &()| TraversalAction::DoChildren(()),
        |_surface, states, &()| {
            let callbacks = std::mem::take(
                &mut states
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .frame_callbacks,
            );
            sent += callbacks.len();
            for callback in callbacks {
                callback.done(time);
            }
        },
        |_, _, &()| true,
    );
    sent
}

delegate_compositor!(AlboxState);
delegate_shm!(AlboxState);
delegate_xdg_shell!(AlboxState);
delegate_seat!(AlboxState);
delegate_output!(AlboxState);

#[cfg(feature = "drm")]
impl smithay::wayland::dmabuf::DmabufHandler for AlboxState {
    fn dmabuf_state(&mut self) -> &mut smithay::wayland::dmabuf::DmabufState {
        self.dmabuf_state
            .as_mut()
            .expect("drm backend has dmabuf state")
    }

    fn dmabuf_imported(
        &mut self,
        _global: &smithay::wayland::dmabuf::DmabufGlobal,
        dmabuf: smithay::backend::allocator::dmabuf::Dmabuf,
        notifier: smithay::wayland::dmabuf::ImportNotifier,
    ) {
        use crate::scanout::BufferFacts;
        use smithay::backend::allocator::Buffer;
        let format = dmabuf.format();
        if !self.supported_dmabuf_formats.contains(&format) {
            eprintln!(
                "BOARD_DMABUF_IMPORT_REJECTED code={:?} modifier={:?}",
                format.code, format.modifier
            );
            self.shared.record(format!(
                "dmabuf_rejected:{:?}:{:?}",
                format.code, format.modifier
            ));
            notifier.failed();
            return;
        }
        println!(
            "BOARD_DMABUF_IMPORT_ACCEPTED code={:?} modifier={:?}",
            format.code, format.modifier
        );
        self.shared.record(format!(
            "dmabuf_accepted:{:?}:{:?}",
            format.code, format.modifier
        ));
        // The display takes only buffers that carry its node.
        if let (Some(node), Some(client)) = (self.scanout_node, notifier.client()) {
            let facts = BufferFacts::of(&dmabuf);
            if self.scanout_marks.admit(client.id(), &facts, dmabuf.weak()) {
                dmabuf.set_node(node);
            }
        }
        let _ = notifier.successful::<Self>();
    }
}

#[cfg(feature = "drm")]
delegate_dmabuf!(AlboxState);
