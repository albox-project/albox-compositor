use std::env;
use std::ffi::OsString;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use albox_compositor_core::{dispatch_evdev_key, AlboxState, ClientState, RuntimeDir, SharedState};
use smithay::backend::input::{InputEvent, KeyboardKeyEvent};
use smithay::backend::renderer::element::surface::{
    render_elements_from_surface_tree, WaylandSurfaceRenderElement,
};
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::draw_render_elements;
use smithay::backend::winit;
use smithay::backend::winit::WinitEvent;
use smithay::reexports::wayland_server::Display;
use smithay::utils::Rectangle;

pub fn run() {
    let runtime = RuntimeDir::prepare().expect("runtime dir");
    let socket_name = "albox-compositor-0";
    let listener = runtime.socket(socket_name).expect("wayland socket");

    let mut display: Display<AlboxState> = Display::new().expect("display");
    let shared = SharedState::new();
    let client_state = ClientState::default();
    let disconnects = client_state.disconnects.clone();
    let mut state = AlboxState::new(&display.handle(), shared.clone());
    state.disconnects = disconnects;

    let mut clients = Vec::new();
    spawn_launcher(&runtime, socket_name, &display, &mut state);

    let (mut backend, mut window) = winit::init::<GlesRenderer>().expect("winit backend");
    let start = Instant::now();
    let mut key_pipe = env::var_os("ALBOX_HOST_KEY_FD")
        .and_then(|value| value.to_string_lossy().parse::<i32>().ok());
    if let Some(fd) = key_pipe {
        unsafe {
            let flags = fcntl(fd, 3);
            fcntl(fd, 4, flags | 2048);
        }
    }

    loop {
        if let Ok(Some(stream)) = listener.accept() {
            if let Ok(client) = display
                .handle()
                .insert_client(stream, Arc::new(state.client_state()))
            {
                if env::var_os("ALBOX_TRUST_FIRST_CLIENT").is_some()
                    && state.shell.trusted_identity().is_none()
                {
                    state.trust_launcher(client.id());
                }
                clients.push(client);
            }
        }
        let _ = display.dispatch_clients(&mut state);
        let _ = display.flush_clients();
        if env::var_os("ALBOX_HEADLESS_HOST").is_some() {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let events = Arc::new(std::sync::Mutex::new(Vec::<WinitEvent>::new()));
        if env::var_os("ALBOX_HEADLESS_HOST").is_none() {
            let collected = events.clone();
            let _ = window.dispatch_new_events(move |event| {
                if matches!(event, WinitEvent::Focus(_) | WinitEvent::Input(_)) {
                    collected.lock().unwrap().push(event);
                }
            });
        }
        for event in events.lock().unwrap().drain(..) {
            match event {
                WinitEvent::Input(InputEvent::Keyboard { event }) => {
                    let code = event.key_code().raw() - 8;
                    let key_state = event.state();
                    let time = start.elapsed().as_millis() as u32;
                    dispatch_evdev_key(&mut state, code, key_state, time);
                }
                WinitEvent::Focus(false) => state.clear_keyboard_focus(),
                WinitEvent::Focus(true) => state.sync_launcher_focus(),
                _ => {}
            }
        }

        if let Some(fd) = key_pipe {
            use std::io::Read;
            use std::os::fd::FromRawFd;
            let mut file = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
            let mut bytes = [0u8; 2];
            match file.read(&mut bytes) {
                Ok(2) => {
                    dispatch_evdev_key(
                        &mut state,
                        bytes[0] as u32,
                        if bytes[1] == 1 {
                            smithay::backend::input::KeyState::Pressed
                        } else {
                            smithay::backend::input::KeyState::Released
                        },
                        start.elapsed().as_millis() as u32,
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                _ => key_pipe = None,
            }
        }

        state.drain_disconnects();

        let headless = env::var_os("ALBOX_HEADLESS_HOST").is_some();
        let size = backend.window_size();
        let damage = Rectangle::from_size(size);
        if !headless {
            if let Ok((renderer, mut framebuffer)) = backend.bind() {
                use smithay::backend::renderer::{Color32F, Frame, Renderer};
                let elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> = state
                    .mapped_surfaces()
                    .iter()
                    .flat_map(|surface| {
                        render_elements_from_surface_tree(
                            renderer,
                            surface,
                            (0, 0),
                            1.0,
                            1.0,
                            Kind::Unspecified,
                        )
                    })
                    .collect();
                if let Ok(mut frame) = renderer.render(
                    &mut framebuffer,
                    size,
                    smithay::utils::Transform::Flipped180,
                ) {
                    let _ = frame.clear(Color32F::new(0.06, 0.0, 0.12, 1.0), &[damage]);
                    let _ = draw_render_elements(&mut frame, 1.0, &elements, &[damage]);
                    let _ = frame.finish();
                }
            }
        }
        if !headless {
            let _ = backend.submit(Some(&[damage]));
        }
        if state.tick() > 0 {
            if let Some(pixel) = state.sample_pixel {
                println!(
                    "COMPOSITOR_FRAME_RENDERED pixel={:02x}{:02x}{:02x}{:02x}",
                    pixel[0], pixel[1], pixel[2], pixel[3]
                );
            } else {
                println!("COMPOSITOR_FRAME_RENDERED");
            }
        }
    }
}

extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

fn spawn_launcher(
    runtime: &RuntimeDir,
    socket_name: &str,
    display: &Display<AlboxState>,
    state: &mut AlboxState,
) -> Option<smithay::reexports::wayland_server::Client> {
    let program = env::var_os("ALBOX_LAUNCHER").or_else(|| env::var_os("ALBOX_KIOSK_LAUNCHER"))?;
    let mut args = env::var_os("ALBOX_LAUNCHER_ARGS")
        .map(|value| shell_words(&value))
        .unwrap_or_default();
    let runtime_path = runtime.path();
    let (client_stream, child_stream) = UnixStream::pair().expect("launcher socket pair");
    use std::os::fd::IntoRawFd;
    let child_fd = child_stream.into_raw_fd();
    args.insert(0, program);
    let child = unsafe {
        Command::new(&args[0])
            .args(&args[1..])
            .env("XDG_RUNTIME_DIR", runtime_path)
            .env("WAYLAND_DISPLAY", socket_name)
            .env("WAYLAND_SOCKET", "3")
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .pre_exec(move || {
                nix_dup2(child_fd, 3);
                Ok(())
            })
            .spawn()
            .expect("spawn launcher")
    };
    Box::leak(Box::new(child));
    let client = display
        .handle()
        .insert_client(client_stream, Arc::new(state.client_state()))
        .expect("insert launcher client");
    state.trust_launcher(client.id());
    Some(client)
}

fn nix_dup2(from: i32, to: i32) {
    extern "C" {
        fn dup2(oldfd: i32, newfd: i32) -> i32;
    }
    unsafe {
        dup2(from, to);
    }
}

fn shell_words(value: &OsString) -> Vec<OsString> {
    value
        .to_string_lossy()
        .split_whitespace()
        .map(OsString::from)
        .collect()
}
