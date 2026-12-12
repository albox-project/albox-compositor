#[cfg(any(feature = "host", feature = "drm"))]
mod backend;
#[cfg(any(feature = "host", feature = "drm"))]
mod launcher;

fn main() {
    let host = cfg!(feature = "host");
    let drm = cfg!(feature = "drm");
    match (host, drm) {
        (true, false) => {
            #[cfg(feature = "host")]
            backend::winit::run();
        }
        (false, true) => {
            #[cfg(feature = "drm")]
            {
                let shared = albox_compositor_core::SharedState::new();
                if let Err(error) = backend::udev::run(shared) {
                    eprintln!("BOARD_DRM_FATAL {error}");
                    std::process::exit(1);
                }
            }
        }
        (true, true) => {
            eprintln!("albox-compositor: choose exactly one backend feature (host or drm)");
            std::process::exit(2);
        }
        (false, false) => {
            eprintln!("albox-compositor: enable one backend feature (host or drm)");
            std::process::exit(2);
        }
    }
}
