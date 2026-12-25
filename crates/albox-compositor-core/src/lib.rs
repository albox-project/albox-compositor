pub mod error_screen;
pub mod input;
pub mod pacing;
pub mod protocols;
pub mod render_gate;
pub mod scanout;
pub mod shell;
pub mod state;

pub use input::{
    dispatch_evdev_key, is_routed_key, keysym_for_evdev_key, AlboxSeat, Chord, Recovery,
    DEFAULT_CHORD, DEFAULT_STOP_FLAG, EVDEV_BACK, EVDEV_DOWN, EVDEV_ENTER, EVDEV_HOME, EVDEV_LEFT,
    EVDEV_MENU, EVDEV_RIGHT, EVDEV_UP,
};
pub use protocols::{send_frames_surface_tree, ClientState};
pub use render_gate::{RenderGate, RenderOutcome, RenderTarget};
pub use shell::{CompositorShell, LauncherIdentity};
pub use state::{AlboxState, RuntimeDir, SharedState};

pub use state::AppFlipTracker;
#[cfg(feature = "drm")]
pub use state::ScanoutOffer;
