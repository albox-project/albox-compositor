use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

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

use albox_ipc::debuglog::debug_line;

use crate::input::AlboxSeat;
use crate::shell::{CompositorShell, LauncherIdentity};

/// Debug sink name: lines go to `<DEBUG_DIR>/compositor.log`.
pub const DEBUG_LOG_NAME: &str = "compositor";

/// How long after a launch the app's first window may still take the screen.
pub const PENDING_ACTIVATION_LIMIT: Duration = Duration::from_secs(30);

/// Keep a debug field value a single token (no spaces, no `=`).
fn debug_token(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Append the ` from= to= label= why=` fields of a focus line.
fn format_focus(out: &mut String, from: &str, to: &str, label: &str, why: &str) {
    use std::fmt::Write;
    let _ = write!(
        out,
        " from={from} to={to} label={} why={why}",
        debug_token(label)
    );
}

/// Pending presentation is valid only for the matching submitted flip.
pub struct AppFlipTracker<T> {
    pending: Option<(u64, T)>,
}

impl<T> Default for AppFlipTracker<T> {
    fn default() -> Self {
        Self { pending: None }
    }
}

impl<T> AppFlipTracker<T> {
    pub fn queued(&mut self, id: u64, snapshot: Option<T>) {
        self.pending = snapshot.map(|snapshot| (id, snapshot));
    }

    pub fn submitted(&mut self, id: u64) -> Option<T> {
        let (expected, snapshot) = self.pending.take()?;
        (expected == id).then_some(snapshot)
    }

    pub fn cancel(&mut self) {
        self.pending = None;
    }
}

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

/// Upper bound of the event lists; they are a recent history, not a journal.
const EVENTS_CAP: usize = 4096;

/// Push, dropping the oldest half first when the list is full.
fn push_event(events: &mut Vec<String>, event: String) {
    if events.len() >= EVENTS_CAP {
        events.drain(..EVENTS_CAP / 2);
    }
    events.push(event);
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
        push_event(&mut self.events.lock().unwrap(), event.into());
    }

    pub fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    /// Number of recorded events, without cloning them.
    pub fn events_len(&self) -> usize {
        self.events.lock().unwrap().len()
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
    /// Debug-only frame-pacing aggregates; inert unless `/run/albox-debug/compositor.log` exists.
    pub pacing: crate::pacing::Pacing,
    pub events: Vec<String>,
    /// When the screen has to be rendered again.
    pub gate: crate::render_gate::RenderGate,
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
    /// Time of a Home press the launcher received and whose release it has not seen.
    pub(crate) home_forwarded: Option<u32>,
    /// Escaped reason of the compositor-owned error screen, when shown.
    error: Option<String>,
    client_labels: std::collections::HashMap<ClientId, String>,
    foreground: Option<(WlSurface, String, u64)>,
    activation_epoch: u64,
    /// App asked to the front before its window appeared, and when.
    pending_activation: Option<(String, Instant)>,
    presented_epoch: Option<u64>,
    app_flip: AppFlipTracker<(WlSurface, u64)>,
    #[cfg(feature = "drm")]
    pub dmabuf_state: Option<smithay::wayland::dmabuf::DmabufState>,
    #[cfg(feature = "drm")]
    pub dmabuf_global: Option<smithay::wayland::dmabuf::DmabufGlobal>,
    #[cfg(feature = "drm")]
    pub supported_dmabuf_formats: smithay::backend::allocator::format::FormatSet,
    #[cfg(feature = "drm")]
    pub feedback_device: Option<(std::path::PathBuf, u64)>,
    /// The display card, while it can show client buffers without a copy.
    #[cfg(feature = "drm")]
    pub(crate) scanout_node: Option<smithay::backend::drm::DrmNode>,
    #[cfg(feature = "drm")]
    pub(crate) scanout_marks:
        crate::scanout::Marks<ClientId, smithay::backend::allocator::dmabuf::WeakDmabuf>,
}

/// What a display that passed the self-test offers to clients.
#[cfg(feature = "drm")]
pub struct ScanoutOffer {
    pub node: smithay::backend::drm::DrmNode,
    pub rules: crate::scanout::ScanoutRules,
    pub formats: Vec<smithay::backend::allocator::Format>,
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

        let mut state = Self {
            compositor_state,
            xdg_shell_state: XdgShellState::new::<Self>(dh),
            shm_state,
            output_state,
            seat_state,
            output,
            seat,
            shell: CompositorShell::new(),
            shared,
            pacing: crate::pacing::Pacing::default(),
            events: Vec::new(),
            gate: Default::default(),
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
            home_forwarded: None,
            error: None,
            client_labels: std::collections::HashMap::new(),
            foreground: None,
            activation_epoch: 0,
            pending_activation: None,
            presented_epoch: None,
            app_flip: AppFlipTracker::default(),
            #[cfg(feature = "drm")]
            dmabuf_state: None,
            #[cfg(feature = "drm")]
            dmabuf_global: None,
            #[cfg(feature = "drm")]
            supported_dmabuf_formats: smithay::backend::allocator::format::FormatSet::default(),
            #[cfg(feature = "drm")]
            feedback_device: None,
            #[cfg(feature = "drm")]
            scanout_node: None,
            #[cfg(feature = "drm")]
            scanout_marks: Default::default(),
        };
        crate::input::install_menu_keymap(&mut state);
        state
    }

    /// Offer the dmabuf formats. With `scanout`, clients are told first about the
    /// formats the display can show, and their fitting buffers may go there.
    #[cfg(feature = "drm")]
    pub fn init_dmabuf(
        &mut self,
        dh: &DisplayHandle,
        formats: smithay::backend::allocator::format::FormatSet,
        device_path: &std::path::Path,
        device_id: u64,
        scanout: Option<ScanoutOffer>,
    ) -> Result<(), String> {
        use smithay::reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags;
        use smithay::wayland::dmabuf::{DmabufFeedbackBuilder, DmabufState};
        if !device_path.exists() {
            return Err(format!(
                "dmabuf feedback device missing: {}",
                device_path.display()
            ));
        }
        self.supported_dmabuf_formats = formats.clone();
        self.scanout_marks
            .set_rules(scanout.as_ref().map(|offer| offer.rules));
        self.scanout_node = scanout.as_ref().map(|offer| offer.node);
        let mut feedback = DmabufFeedbackBuilder::new(device_id, formats);
        if let Some(offer) = scanout {
            feedback = feedback.add_preference_tranche(
                offer.node.dev_id(),
                Some(TrancheFlags::Scanout),
                offer.formats,
            );
        }
        let feedback = feedback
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

    pub(crate) fn record_event(&mut self, event: &str) {
        push_event(&mut self.events, event.into());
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

    pub fn label_in_use(&self, label: &str) -> bool {
        self.client_labels
            .values()
            .any(|existing| existing == label)
    }

    pub fn drain_disconnects(&mut self) {
        let ids = std::mem::take(&mut *self.disconnects.lock().unwrap());
        for id in ids {
            let label = self.client_labels.remove(&id);
            if label.is_some() && label.as_deref() == self.pending_label() {
                self.cancel_pending_activation();
            }
            if self.foreground.as_ref().is_some_and(|(surface, _, _)| {
                surface.client().map_or(true, |client| client.id() == id)
            }) {
                self.select_launcher();
            }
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
        self.cancel_pending_activation();
        self.foreground = None;
        self.app_flip.cancel();
        self.presented_epoch = None;
        self.shell.clear_launcher();
        self.launcher_sample_pixel = None;
        self.clear_keyboard_focus();
        self.shared.record("launcher_cleared");
    }

    pub fn set_host_focus_gate(&mut self, allowed: Option<bool>) {
        self.host_focus_gate = allowed;
        if allowed == Some(false) {
            self.invalidate_app_frame();
            self.clear_keyboard_focus();
        } else if allowed == Some(true) {
            self.focus_foreground();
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

    /// A null buffer or the end of the window role takes a surface off the screen.
    /// Does nothing if it was not mapped, as in the empty first xdg-shell commit.
    pub(crate) fn unmap_surface(&mut self, surface: &WlSurface) {
        if !self.mapped.contains(surface) {
            return;
        }
        self.mapped.retain(|existing| existing != surface);
        if self.surface_is_trusted_launcher(surface) {
            self.shared.record("launcher_buffer_unmapped");
            println!("LAUNCHER_BUFFER_UNMAPPED");
        }
        self.revoke_surface(surface);
    }

    /// A mapped surface lost its buffer: drop its sample and keyboard focus.
    /// A trusted toplevel stays registered so it can remap; it is rendered
    /// and focused again only once mapped (see `mapped_surfaces`).
    pub fn revoke_surface(&mut self, surface: &WlSurface) {
        if self.shell.is_launcher_surface(surface) {
            self.launcher_sample_pixel = None;
        }
        if self
            .foreground
            .as_ref()
            .is_some_and(|(selected, _, _)| selected == surface)
        {
            self.select_launcher();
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

    /// True for a window of the launcher or of a labelled app: it fills the screen.
    pub(crate) fn is_kiosk_window(&self, surface: &WlSurface) -> bool {
        self.shell.is_launcher_surface(surface)
            || surface
                .client()
                .is_some_and(|client| self.client_labels.contains_key(&client.id()))
    }

    /// Size every live kiosk window to the output; no-op when unchanged.
    pub fn configure_windows(&mut self) {
        let size = self.output_logical_size();
        for toplevel in self.xdg_shell_state.toplevel_surfaces() {
            if toplevel.alive() && self.is_kiosk_window(toplevel.wl_surface()) {
                self.shell.configure_toplevel(toplevel, None, size);
            }
        }
    }

    fn valid_surface(&self, surface: &WlSurface) -> bool {
        surface.alive()
            && self.mapped.contains(surface)
            && crate::shell::CompositorShell::surface_is_configured(surface)
    }

    /// Bring an app to the front, now or when its first window appears.
    pub fn activate_app(&mut self, label: &str) -> Result<(), &'static str> {
        self.activate_app_at(label, Instant::now())
    }

    /// `activate_app` with the request time given, so that tests need not wait.
    #[doc(hidden)]
    pub fn activate_app_at(&mut self, label: &str, requested: Instant) -> Result<(), &'static str> {
        if !self.kiosk_mode || !self.label_in_use(label) {
            return Err("app_unavailable");
        }
        let clients: Vec<_> = self
            .client_labels
            .iter()
            .filter(|(_, name)| name.as_str() == label)
            .collect();
        if clients.len() != 1
            || self
                .shell
                .trusted_identity()
                .is_some_and(|identity| identity.matches_client(clients[0].0))
        {
            return Err("app_unavailable");
        }
        let toplevels: Vec<_> = self
            .xdg_shell_state
            .toplevel_surfaces()
            .iter()
            .filter(|top| {
                top.alive()
                    && top
                        .wl_surface()
                        .client()
                        .is_some_and(|client| client.id() == *clients[0].0)
            })
            .collect();
        let single = toplevels.len() <= 1;
        let surface = toplevels.first().map(|top| top.wl_surface().clone());
        // The newest request replaces an older one, whatever its result.
        self.pending_activation = None;
        if !single {
            return Err("app_unavailable");
        }
        let Some(surface) = surface.filter(|surface| self.valid_surface(surface)) else {
            self.pending_activation = Some((label.to_owned(), requested));
            return Ok(());
        };
        if self
            .foreground
            .as_ref()
            .map_or(true, |(selected, _, _)| *selected != surface)
        {
            self.app_flip.cancel();
            self.activation_epoch = self.activation_epoch.wrapping_add(1);
            self.foreground = Some((surface, label.to_owned(), self.activation_epoch));
        }
        self.focus_foreground();
        Ok(())
    }

    fn pending_label(&self) -> Option<&str> {
        self.pending_activation
            .as_ref()
            .map(|(label, _)| label.as_str())
    }

    pub fn cancel_pending_activation(&mut self) {
        self.pending_activation = None;
    }

    /// A surface was mapped. If it is a window of the app that waits for the front,
    /// try once to show it; the request ends here whatever the result.
    pub fn complete_pending_activation(&mut self, surface: &WlSurface) {
        let Some((label, requested)) = self.pending_activation.clone() else {
            return;
        };
        let is_window = self
            .xdg_shell_state
            .toplevel_surfaces()
            .iter()
            .any(|top| top.wl_surface() == surface);
        let owner = surface.client().map(|client| client.id());
        if !is_window || owner.and_then(|id| self.client_label(&id)) != Some(label.as_str()) {
            return;
        }
        if requested.elapsed() < PENDING_ACTIVATION_LIMIT {
            let _ = self.activate_app(&label);
        }
        self.pending_activation = None;
    }

    pub fn selected_app_snapshot(&self) -> Option<(WlSurface, String, u64)> {
        let (surface, label, epoch) = self.foreground.as_ref()?;
        self.valid_surface(surface)
            .then(|| (surface.clone(), label.clone(), *epoch))
    }

    /// The DRM backend calls this only after attempting queue_frame. A failure
    /// discards the rendered snapshot, rather than treating rendering as a flip.
    pub fn queue_app_flip(&mut self, id: u64, app_rendered: bool, queued: bool) {
        self.app_flip.cancel();
        if queued && app_rendered && self.error.is_none() && self.host_focus_gate != Some(false) {
            let snapshot = self
                .selected_app_snapshot()
                .map(|(surface, _, epoch)| (surface, epoch));
            self.app_flip.queued(id, snapshot);
        }
    }

    /// Consume only the matching successfully submitted flip. A failed submit
    /// clears the slot so a later successful queue can retry the first frame.
    pub fn complete_app_flip(&mut self, id: u64, submitted: bool) {
        if submitted {
            if let Some((surface, epoch)) = self.app_flip.submitted(id) {
                self.app_presented(&surface, epoch);
            }
        } else {
            self.app_flip.cancel();
        }
    }

    fn invalidate_app_frame(&mut self) {
        // Interruptions invalidate the queued flip, not the activation. In
        // particular, an app already presented before an error or focus loss
        // must not acquire another first-frame marker after recovery.
        self.app_flip.cancel();
    }

    pub fn app_presented(&mut self, surface: &WlSurface, epoch: u64) {
        if self.error.is_none()
            && self.host_focus_gate != Some(false)
            && self.presented_epoch != Some(epoch)
            && self
                .selected_app_snapshot()
                .is_some_and(|(selected, _, current)| selected == *surface && current == epoch)
        {
            let label = &self.foreground.as_ref().unwrap().1;
            println!("CONTROL_APP_PRESENTED label={label}");
            self.shared
                .record(format!("CONTROL_APP_PRESENTED label={label}"));
            self.presented_epoch = Some(epoch);
        }
    }

    pub fn select_launcher(&mut self) {
        self.foreground = None;
        self.app_flip.cancel();
        self.presented_epoch = None;
        self.focus_foreground();
    }

    pub fn sync_launcher_focus(&mut self) {
        self.focus_foreground();
    }

    /// The focus stays: libinput has already released the keys this device held,
    /// and the next key may come from another device or after a replug.
    pub fn input_device_removed(&mut self, name: &str) {
        self.shared.record(format!("input_removed:{name}"));
    }

    pub fn focus_foreground(&mut self) {
        if self.host_focus_gate == Some(false) || self.error.is_some() {
            self.clear_keyboard_focus_why("gate_or_error");
            return;
        }
        let target = self
            .selected_app_snapshot()
            .map(|(surface, _, _)| surface)
            .or_else(|| {
                if self.foreground.is_some() {
                    return None;
                }
                self.shell
                    .configured_toplevel(self.xdg_shell_state.toplevel_surfaces())
                    .map(|top| top.wl_surface().clone())
                    .filter(|surface| self.valid_surface(surface))
            });
        let Some(surface) = target else {
            self.clear_keyboard_focus_why("no_target");
            return;
        };
        if self.seat.keyboard().current_focus().as_ref() == Some(&surface) {
            return;
        }
        let from = self.focus_kind();
        self.clear_keyboard_focus_silent();
        let serial = SERIAL_COUNTER.next_serial();
        let is_app = self.foreground.is_some();
        self.seat.keyboard().set_focus(self, Some(surface), serial);
        let this = &*self;
        debug_line(DEBUG_LOG_NAME, "COMPOSITOR_FOCUS", |out| {
            let label = this
                .foreground
                .as_ref()
                .map_or("-", |(_, label, _)| label.as_str());
            let to = if is_app { "app" } else { "launcher" };
            format_focus(out, from, to, label, "focus_foreground");
        });
        if is_app {
            if let Some((_, label, _)) = &self.foreground {
                println!("CONTROL_APP_FOCUS label={label}");
                self.shared
                    .record(format!("CONTROL_APP_FOCUS label={label}"));
            }
        } else {
            self.launcher_focus_serial = Some(serial);
            self.shared.record("launcher_focus");
            self.record_event("launcher_focus");
        }
    }

    pub fn keyboard_focus_is_foreground(&self) -> bool {
        if self.error.is_some() || self.host_focus_gate == Some(false) {
            return false;
        }
        let focus = self.seat.keyboard().current_focus();
        focus
            .as_ref()
            .is_some_and(|surface| self.mapped_surfaces().first() == Some(surface))
    }

    pub fn clear_keyboard_focus(&mut self) {
        self.clear_keyboard_focus_why("clear");
    }

    fn clear_keyboard_focus_silent(&mut self) {
        crate::input::release_forwarded_home(self, None);
        let serial = SERIAL_COUNTER.next_serial();
        self.seat.keyboard().set_focus(self, None, serial);
        self.launcher_focus_serial = None;
    }

    fn clear_keyboard_focus_why(&mut self, why: &'static str) {
        let from = self.focus_kind();
        self.clear_keyboard_focus_silent();
        if from != "none" {
            debug_line(DEBUG_LOG_NAME, "COMPOSITOR_FOCUS", |out| {
                format_focus(out, from, "none", "-", why);
            });
        }
    }

    /// Coarse keyboard focus class for debug lines: none, launcher, app or other.
    pub(crate) fn focus_kind(&self) -> &'static str {
        let focus = self.seat.keyboard().current_focus();
        match focus.as_ref() {
            None => "none",
            Some(surface) if surface.alive() && self.shell.is_launcher_surface(surface) => {
                "launcher"
            }
            Some(_) if self.foreground.is_some() => "app",
            Some(_) => "other",
        }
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
        self.invalidate_app_frame();
        self.error = Some(crate::error_screen::escape_reason(reason));
        self.clear_keyboard_focus();
        self.shared.record("error_shown");
    }

    pub fn clear_error(&mut self) {
        if self.error.take().is_some() {
            self.shared.record("error_cleared");
            self.focus_foreground();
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
            .filter(|surface| self.valid_surface(surface));
        let app = self.selected_app_snapshot().map(|(surface, _, _)| surface);
        app.into_iter().chain(launcher).collect()
    }

    pub fn tick(&mut self) -> usize {
        self.frame_time = self.frame_time.wrapping_add(16);
        let time = self.frame_time;
        let mut sent = 0;
        for surface in self.mapped_surfaces() {
            sent += crate::protocols::send_frames_surface_tree(&surface, time);
        }
        if sent > 0 {
            self.record_event("frame");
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
            self.record_event("frame");
            self.shared.record("frame");
        }
        sent
    }

    pub fn configure_output(&mut self, size: (u32, u32), refresh: u32) {
        self.pacing.set_refresh_millihz(refresh);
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
        self.configure_windows();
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

#[cfg(test)]
pub(crate) mod flip_tests {
    use super::{format_focus, AppFlipTracker};

    /// True when `line` matches `^[A-Z0-9_]+( [a-z0-9_]+=[^ ]+)* t_ms=[0-9]+$`.
    pub(crate) fn line_grammar_ok(line: &str) -> bool {
        let mut parts = line.split(' ');
        let Some(tag) = parts.next() else {
            return false;
        };
        if tag.is_empty()
            || !tag
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            return false;
        }
        let rest: Vec<&str> = parts.collect();
        let Some((last, fields)) = rest.split_last() else {
            return false;
        };
        let t_ok = last
            .strip_prefix("t_ms=")
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        t_ok && fields.iter().all(|f| {
            f.split_once('=').is_some_and(|(k, v)| {
                !k.is_empty()
                    && k.chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                    && !v.is_empty()
            })
        })
    }

    #[test]
    fn events_are_bounded() {
        let shared = super::SharedState::new();
        let mut last_len = 0;
        for i in 0..10_000 {
            shared.record(format!("e{i}"));
            let len = shared.events_len();
            assert!(len <= super::EVENTS_CAP && len != last_len);
            last_len = len;
        }
        assert_eq!(shared.events().last().unwrap(), "e9999");
    }

    #[test]
    fn format_focus_matches_grammar() {
        let mut out = String::new();
        format_focus(&mut out, "launcher", "app", "my app=1", "focus_foreground");
        assert_eq!(
            out,
            " from=launcher to=app label=my_app_1 why=focus_foreground"
        );
        assert!(line_grammar_ok(&format!("COMPOSITOR_FOCUS{out} t_ms=12")));
        assert!(!line_grammar_ok("COMPOSITOR_FOCUS a b t_ms=1"));
    }

    #[test]
    fn focus_closure_not_called_when_log_absent() {
        let mut called = false;
        super::debug_line("albox-t914-absent", "COMPOSITOR_FOCUS", |_| called = true);
        assert!(!called);
    }

    #[test]
    fn drm_app_presented_only_after_successful_flip() {
        let mut tracker = AppFlipTracker::<(&str, u64)>::default();
        assert_eq!(
            tracker.submitted(1),
            None,
            "mint and activation never queue a flip"
        );
        tracker.queued(1, None);
        assert_eq!(tracker.submitted(1), None, "launcher-only frame");
        tracker.queued(2, Some(("app", 1)));
        assert_eq!(tracker.submitted(3), None, "stale flip id");
        tracker.queued(4, Some(("app", 1)));
        tracker.cancel();
        assert_eq!(tracker.submitted(4), None, "failed submit");
        tracker.queued(5, Some(("app", 1)));
        assert_eq!(
            tracker.submitted(5),
            Some(("app", 1)),
            "retry after failed submit"
        );
        assert_eq!(tracker.submitted(5), None, "one completion per flip");
    }
}
