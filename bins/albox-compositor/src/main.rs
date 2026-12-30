#[cfg(any(feature = "host", feature = "drm"))]
mod backend;
#[cfg(any(feature = "host", feature = "drm"))]
mod config;
#[cfg_attr(not(any(feature = "host", feature = "drm")), allow(dead_code))]
mod control;

/// Exit status for a missing or invalid config.
#[cfg(any(feature = "host", feature = "drm"))]
const EXIT_CONFIG: i32 = 3;

fn version_line() -> String {
    let hash = option_env!("ALBOX_GIT_HASH")
        .map(str::trim)
        .filter(|h| !h.is_empty());
    format!(
        "albox-compositor {} {}",
        env!("CARGO_PKG_VERSION"),
        hash.unwrap_or("unknown")
    )
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("{}", version_line());
        return;
    }
    let host = cfg!(feature = "host");
    let drm = cfg!(feature = "drm");
    match (host, drm) {
        (true, false) => {
            #[cfg(feature = "host")]
            {
                config::install_signal_handlers();
                let config = config::load().unwrap_or_else(|_| std::process::exit(EXIT_CONFIG));
                backend::winit::run(config);
            }
        }
        (false, true) => {
            #[cfg(feature = "drm")]
            {
                config::install_signal_handlers();
                let config = config::load().unwrap_or_else(|_| std::process::exit(EXIT_CONFIG));
                let shared = albox_compositor_core::SharedState::new();
                if let Err(error) = backend::udev::run(shared, config) {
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

#[cfg(test)]
mod tests {
    #[test]
    fn version_line_has_package_version() {
        assert!(super::version_line().starts_with(concat!(
            "albox-compositor ",
            env!("CARGO_PKG_VERSION"),
            " "
        )));
    }
}

fn   zz_probe( ) {   }
