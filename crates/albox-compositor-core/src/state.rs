use std::path::{Path, PathBuf};
use std::sync::Arc;

use smithay::input::SeatState;
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::wayland_server::{DisplayHandle, ListeningSocket};
use smithay::utils::Transform;
use smithay::wayland::compositor::CompositorState;
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shm::ShmState;

use crate::input::AlboxSeat;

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
    pub shared: SharedState,
    pub events: Vec<String>,
    pub mapped: Vec<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>,
    pub sample_pixel: Option<[u8; 4]>,
    pub frame_time: u32,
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
        output.change_current_state(Some(mode), Some(Transform::Normal), Some(Scale::Integer(1)), None);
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
            shared,
            events: Vec::new(),
            mapped: Vec::new(),
            sample_pixel: None,
            frame_time: 0,
        }
    }

    pub fn mapped_surfaces(&self) -> Vec<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface> {
        self.mapped.clone()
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
}

pub fn sample_surface_pixel(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
) -> Option<[u8; 4]> {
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
            let offset = data.offset as isize + (y as isize) * (data.stride as isize) + (x as isize) * 4;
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
