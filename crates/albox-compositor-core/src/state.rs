use std::path::{Path, PathBuf};
use std::sync::Arc;

use smithay::input::SeatState;
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{DisplayHandle, ListeningSocket, Resource};
use smithay::utils::{IsAlive, Logical, Serial, Size, Transform, SERIAL_COUNTER};
use smithay::wayland::compositor::CompositorState;
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shm::ShmState;

use crate::input::AlboxSeat;
use crate::shell::{CompositorShell, LauncherIdentity};

pub struct RuntimeDir {
    path: PathBuf,
    owned: bool,
}

impl RuntimeDir {
    pub fn prepare() -> std::io::Result<Self> {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
            let path = PathBuf::from(dir);
            let metadata = std::fs::metadata(&path)?;
            use std::os::unix::fs::MetadataExt;
            if metadata.uid() != libc_getuid() || metadata.mode() & 0o077 != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "XDG_RUNTIME_DIR must be owned by this user and mode 0700",
                ));
            }
            return Ok(Self { path, owned: false });
        }

        let base = std::env::temp_dir().join(format!("albox-compositor-{}", std::process::id()));
        std::fs::create_dir_all(&base)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self {
            path: base,
            owned: true,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn socket(&self, name: &str) -> std::io::Result<ListeningSocket> {
        let path = self.path.join(name);
        if path.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                "Wayland socket already exists; refusing to clobber another compositor",
            ));
        }
        std::env::set_var("XDG_RUNTIME_DIR", &self.path);
        ListeningSocket::bind(name).map_err(|error| std::io::Error::other(error.to_string()))
    }
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        if self.owned {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

fn libc_getuid() -> u32 {
    #[cfg(unix)]
    {
        extern "C" {
            fn getuid() -> u32;
        }
        unsafe { getuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

#[derive(Clone)]
pub struct SharedState {
    pub events: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Default for SharedState {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedState {
    pub fn new() -> Self {
        Self {
            events: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    pub fn record(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }

    pub fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

pub struct AlboxState {
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub shm_state: ShmState,
    pub output_state: OutputManagerState,
    pub seat_state: SeatState<Self>,
    pub output: Output,
    pub seat: AlboxSeat,
    pub shell: CompositorShell,
    pub shared: SharedState,
    pub events: Vec<String>,
    pub mapped: Vec<WlSurface>,
    pub sample_pixel: Option<[u8; 4]>,
    pub launcher_sample_pixel: Option<[u8; 4]>,
    pub host_focus_gate: Option<bool>,
    pub frame_time: u32,
    pub launcher_focus_serial: Option<Serial>,
    pub disconnects: Arc<std::sync::Mutex<Vec<ClientId>>>,
    pub kiosk_mode: bool,
    /// Recovery chord recogniser; `None` leaves every key path unchanged.
    pub recovery: Option<crate::input::Recovery>,
    /// Set when the recovery chord fired; the backend turns it into a clean shutdown.
    pub stop_requested: bool,
    /// Escaped reason of the compositor-owned error screen, when shown.
    error: Option<String>,
    client_labels: std::collections::HashMap<ClientId, String>,
    #[cfg(feature = "drm")]
    pub dmabuf_state: Option<smithay::wayland::dmabuf::DmabufState>,
    #[cfg(feature = "drm")]
    pub dmabuf_global: Option<smithay::wayland::dmabuf::DmabufGlobal>,
    #[cfg(feature = "drm")]
    pub supported_dmabuf_formats: smithay::backend::allocator::format::FormatSet,
    #[cfg(feature = "drm")]
    pub feedback_device: Option<(std::path::PathBuf, u64)>,
}

impl AlboxState {
    pub fn new(dh: &DisplayHandle, shared: SharedState) -> Self {
        let compositor_state = CompositorState::new::<Self>(dh);
        let shm_state = ShmState::new::<Self>(dh, vec![]);
        let output_state = OutputManagerState::new();
        let mut seat_state = SeatState::<Self>::new();
        let seat = AlboxSeat::new(dh, &mut seat_state);

        let output = Output::new(
            "albox-output-0".into(),
            PhysicalProperties {
                size: (256, 144).into(),
                subpixel: Subpixel::Unknown,
                make: "Albox".into(),
                model: "Nested".into(),
            },
        );
        let mode = Mode {
            size: (640, 360).into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            None,
        );
        output.set_preferred(mode);
        let _global = output.create_global::<Self>(dh);

        Self {
            compositor_state,
            xdg_shell_state: XdgShellState::new::<Self>(dh),
            shm_state,
            output_state,
            seat_state,
            output,
            seat,
            shell: CompositorShell::new(),
            shared,
            events: Vec::new(),
            mapped: Vec::new(),
            sample_pixel: None,
            launcher_sample_pixel: None,
            host_focus_gate: None,
            frame_time: 0,
            launcher_focus_serial: None,
            disconnects: Arc::new(std::sync::Mutex::new(Vec::new())),
            kiosk_mode: false,
            recovery: None,
            stop_requested: false,
            error: None,
            client_labels: std::collections::HashMap::new(),
            #[cfg(feature = "drm")]
            dmabuf_state: None,
            #[cfg(feature = "drm")]
            dmabuf_global: None,
            #[cfg(feature = "drm")]
            supported_dmabuf_formats: smithay::backend::allocator::format::FormatSet::default(),
            #[cfg(feature = "drm")]
            feedback_device: None,
        }
    }

    #[cfg(feature = "drm")]
    pub fn init_dmabuf(
        &mut self,
        dh: &DisplayHandle,
        formats: smithay::backend::allocator::format::FormatSet,
        device_path: &std::path::Path,
        device_id: u64,
    ) -> Result<(), String> {
        use smithay::wayland::dmabuf::{DmabufFeedbackBuilder, DmabufState};
        if !device_path.exists() {
            return Err(format!(
                "dmabuf feedback device missing: {}",
                device_path.display()
            ));
        }
        self.supported_dmabuf_formats = formats.clone();
        let feedback = DmabufFeedbackBuilder::new(device_id, formats)
            .build()
            .map_err(|error| format!("dmabuf feedback: {error}"))?;
        if self.dmabuf_state.is_none() {
            let mut dmabuf_state = DmabufState::new();
            let global = dmabuf_state.create_global_with_default_feedback::<Self>(dh, &feedback);
            self.dmabuf_state = Some(dmabuf_state);
            self.dmabuf_global = Some(global);
        } else if let (Some(state), Some(global)) =
            (self.dmabuf_state.as_ref(), self.dmabuf_global.as_ref())
        {
            state.set_default_feedback(global, &feedback);
        }
        self.feedback_device = Some((device_path.to_path_buf(), device_id));
        println!(
            "BOARD_DMABUF_FEEDBACK device={} dev_t={} formats={} bound_version=5",
            device_path.display(),
            device_id,
            self.supported_dmabuf_formats.iter().count()
        );
        Ok(())
    }

    pub fn client_state(&self) -> crate::protocols::ClientState {
        crate::protocols::ClientState {
            disconnects: self.disconnects.clone(),
            ..Default::default()
        }
    }

    /// Record the label of a client minted over the control socket.
    pub fn label_client(&mut self, id: ClientId, label: String) {
        self.client_labels.insert(id, label);
    }

    pub fn client_label(&self, id: &ClientId) -> Option<&str> {
        self.client_labels.get(id).map(String::as_str)
    }

    pub fn drain_disconnects(&mut self) {
        let ids = std::mem::take(&mut *self.disconnects.lock().unwrap());
        for id in ids {
            self.client_labels.remove(&id);
            if self
                .shell
                .trusted_identity()
                .map(|identity| identity.matches_client(&id))
                .unwrap_or(false)
            {
                self.clear_launcher();
            }
        }
    }

    pub fn trust_launcher(&mut self, id: ClientId) {
        self.kiosk_mode = true;
        self.shell
            .trust_launcher(LauncherIdentity::from_client_id(id));
        self.launcher_sample_pixel = None;
        self.shared.record("launcher_trusted");
    }

    pub fn clear_launcher(&mut self) {
        self.shell.clear_launcher();
        self.launcher_sample_pixel = None;
        self.clear_keyboard_focus();
        self.shared.record("launcher_cleared");
    }

    pub fn set_host_focus_gate(&mut self, allowed: Option<bool>) {
        self.host_focus_gate = allowed;
        if allowed == Some(false) {
            self.clear_keyboard_focus();
        } else if allowed == Some(true) {
            self.focus_configured_launcher();
        }
    }

    pub fn is_kiosk(&self) -> bool {
        self.kiosk_mode
    }

    pub fn register_toplevel(
        &mut self,
        toplevel: &smithay::wayland::shell::xdg::ToplevelSurface,
    ) -> bool {
        self.shell.register_toplevel(toplevel)
    }

    /// A mapped surface lost its buffer: drop its sample and keyboard focus.
    /// A trusted toplevel stays registered so it can remap; it is rendered
    /// and focused again only once mapped (see `mapped_surfaces`).
    pub fn revoke_surface(&mut self, surface: &WlSurface) {
        if self.shell.is_launcher_surface(surface) {
            self.launcher_sample_pixel = None;
        }
        if self.seat.keyboard().current_focus().as_ref() == Some(surface) {
            self.clear_keyboard_focus();
        }
    }

    /// Output size in logical pixels (mode, transform and scale applied);
    /// never zero.
    pub fn output_logical_size(&self) -> Size<i32, Logical> {
        let mode = self
            .output
            .current_mode()
            .map(|m| m.size)
            .unwrap_or_default();
        let physical = self.output.current_transform().transform_size(mode);
        let scale = self.output.current_scale().fractional_scale();
        let dim = |v: i32| ((v as f64 / scale).round() as i32).max(1);
        (dim(physical.w), dim(physical.h)).into()
    }

    /// Size every live trusted toplevel to the output; no-op when unchanged.
    pub fn configure_launcher(&mut self) {
        let size = self.output_logical_size();
        for toplevel in self.xdg_shell_state.toplevel_surfaces() {
            if toplevel.alive() && self.shell.is_launcher_surface(toplevel.wl_surface()) {
                self.shell.configure_toplevel(toplevel, None, size);
            }
        }
    }

    pub fn sync_launcher_focus(&mut self) {
        if self.host_focus_gate == Some(false) {
            return;
        }
        self.focus_configured_launcher();
    }

    fn focus_configured_launcher(&mut self) {
        if self.host_focus_gate == Some(false) {
            return;
        }
        let toplevels = self.xdg_shell_state.toplevel_surfaces();
        if let Some(toplevel) = self.shell.configured_toplevel(toplevels) {
            let surface = toplevel.wl_surface().clone();
            let focused = self.seat.keyboard().current_focus();
            if focused.as_ref() == Some(&surface) {
                return;
            }
            let clear_serial = SERIAL_COUNTER.next_serial();
            self.seat.keyboard().set_focus(self, None, clear_serial);
            let serial = SERIAL_COUNTER.next_serial();
            self.seat.keyboard().set_focus(self, Some(surface), serial);
            self.launcher_focus_serial = Some(serial);
            self.shared.record("launcher_focus");
            self.events.push("launcher_focus".into());
        }
    }

    pub fn clear_keyboard_focus(&mut self) {
        let serial = SERIAL_COUNTER.next_serial();
        self.seat.keyboard().set_focus(self, None, serial);
        self.launcher_focus_serial = None;
    }

    pub fn surface_is_trusted_launcher(&self, surface: &WlSurface) -> bool {
        self.shell
            .trusted_identity()
            .map(|identity| identity.matches_surface(surface))
            .unwrap_or(false)
    }

    pub fn record_launcher_sample(&mut self, surface: &WlSurface, pixel: Option<[u8; 4]>) {
        if self.surface_is_trusted_launcher(surface) && self.shell.is_launcher_surface(surface) {
            self.launcher_sample_pixel = pixel;
        }
    }

    pub fn keyboard_focus_is_launcher(&self) -> bool {
        let focus = self.seat.keyboard().current_focus();
        focus
            .as_ref()
            .map(|surface| surface.alive() && self.shell.is_launcher_surface(surface))
            .unwrap_or(false)
    }

    /// Show the full-screen error screen (no client needed). The reason is
    /// escaped and capped; keyboard focus is dropped while it is up.
    pub fn show_error(&mut self, reason: &str) {
        self.error = Some(crate::error_screen::escape_reason(reason));
        self.clear_keyboard_focus();
        self.shared.record("error_shown");
    }

    pub fn clear_error(&mut self) {
        if self.error.take().is_some() {
            self.shared.record("error_cleared");
            self.sync_launcher_focus();
        }
    }

    pub fn error_text(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Surfaces to draw, topmost first. The error screen hides everything. In
    /// kiosk mode the launcher is the bottom layer and windows of labelled app
    /// clients sit above it; without labels (PoC) only the launcher shows.
    pub fn mapped_surfaces(&self) -> Vec<WlSurface> {
        if self.error.is_some() {
            return Vec::new();
        }
        if !self.kiosk_mode {
            return self.mapped.clone();
        }
        let launcher = self
            .shell
            .launcher_surfaces()
            .into_iter()
            .filter(|surface| self.mapped.contains(surface));
        let apps = self
            .xdg_shell_state
            .toplevel_surfaces()
            .iter()
            .map(|toplevel| toplevel.wl_surface().clone())
            .filter(|surface| {
                self.mapped.contains(surface)
                    && !self.shell.is_launcher_surface(surface)
                    && surface
                        .client()
                        .is_some_and(|client| self.client_labels.contains_key(&client.id()))
            })
            .collect::<Vec<_>>();
        apps.into_iter().chain(launcher).collect()
    }

    pub fn tick(&mut self) -> usize {
        self.frame_time = self.frame_time.wrapping_add(16);
        let time = self.frame_time;
        let mut sent = 0;
        for surface in self.mapped_surfaces() {
            sent += crate::protocols::send_frames_surface_tree(&surface, time);
        }
        if sent > 0 {
            self.events.push("frame".into());
            self.shared.record("frame");
        }
        sent
    }

    pub fn present_frame(&mut self, time: u32) -> usize {
        let mut sent = 0;
        for surface in self.mapped_surfaces() {
            sent += crate::protocols::send_frames_surface_tree(&surface, time);
        }
        if sent > 0 {
            self.frame_time = time;
            self.events.push("frame".into());
            self.shared.record("frame");
        }
        sent
    }

    pub fn configure_output(&mut self, size: (u32, u32), refresh: u32) {
        let mode = Mode {
            size: (size.0 as i32, size.1 as i32).into(),
            refresh: refresh as i32,
        };
        self.output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            None,
        );
        self.output.set_preferred(mode);
        self.configure_launcher();
    }
}

pub fn sample_surface_pixel(surface: &WlSurface) -> Option<[u8; 4]> {
    smithay::wayland::compositor::with_states(surface, |states| {
        let mut attributes = states
            .cached_state
            .get::<smithay::wayland::compositor::SurfaceAttributes>();
        let smithay::wayland::compositor::BufferAssignment::NewBuffer(buffer) =
            attributes.current().buffer.as_ref()?
        else {
            return None;
        };
        smithay::wayland::shm::with_buffer_contents(buffer, |ptr, _len, data| {
            let x = 32i32;
            let y = 32i32;
            if x >= data.width || y >= data.height {
                return None;
            }
            let offset =
                data.offset as isize + (y as isize) * (data.stride as isize) + (x as isize) * 4;
            if offset < 0 {
                return None;
            }
            let bytes = unsafe { std::slice::from_raw_parts(ptr.add(offset as usize), 4) };
            Some([bytes[0], bytes[1], bytes[2], bytes[3]])
        })
        .ok()
        .flatten()
    })
}
