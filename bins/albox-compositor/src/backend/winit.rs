use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use albox_compositor_core::{dispatch_evdev_key, AlboxState, ClientState, RuntimeDir, SharedState};
use smithay::backend::input::{InputEvent, KeyState, KeyboardKeyEvent};
use smithay::backend::renderer::element::surface::{
    render_elements_from_surface_tree, WaylandSurfaceRenderElement,
};
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::draw_render_elements;
use smithay::backend::winit::{self, WinitEvent};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Display;
use smithay::utils::{IsAlive, Physical, Rectangle, Size};

static TERMINATE: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigterm(_: i32) {
    TERMINATE.store(true, Ordering::SeqCst);
}

extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
    fn dup2(oldfd: i32, newfd: i32) -> i32;
    fn close(fd: i32) -> i32;
    fn _exit(status: i32) -> !;
}

const SIGTERM: i32 = 15;
const F_GETFL: i32 = 3;
const F_SETFL: i32 = 4;
const O_NONBLOCK: i32 = 2048;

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

    let (mut backend, mut window) = winit::init::<GlesRenderer>().expect("winit backend");
    let headless = env::var_os("ALBOX_HEADLESS_HOST").is_some();
    let start = Instant::now();
    let mut key_pipe = env::var_os("ALBOX_HOST_KEY_FD")
        .and_then(|value| value.to_string_lossy().parse::<i32>().ok());
    if let Some(fd) = key_pipe {
        unsafe {
            let flags = fcntl(fd, F_GETFL);
            fcntl(fd, F_SETFL, flags | O_NONBLOCK);
        }
    }

    if !headless {
        let initial = Arc::new(Mutex::new(Vec::<WinitEvent>::new()));
        {
            let events = initial.clone();
            let _ = window.dispatch_new_events(|event| {
                if matches!(event, WinitEvent::Focus(_)) {
                    events.lock().unwrap().push(event);
                }
            });
        }
        let saw_focus = !initial.lock().unwrap().is_empty();
        state.set_host_focus_gate(Some(!saw_focus));
        for event in initial.lock().unwrap().drain(..) {
            apply_winit_event(&mut state, event, None);
        }
    }
    let mut output_size = backend.window_size();
    if !headless {
        state.configure_output((output_size.w as u32, output_size.h as u32), 60_000);
    }
    let launcher = spawn_launcher(&runtime, socket_name, &display, &mut state);
    let launcher = Arc::new(Mutex::new(launcher));
    start_shutdown_watchdog(launcher.clone());
    unsafe {
        signal(SIGTERM, on_sigterm);
    }

    let mut clients = Vec::new();
    let mut render_pending = true;
    let mut last_frame = Instant::now() - Duration::from_secs(1);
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

        let events = Arc::new(Mutex::new(Vec::<WinitEvent>::new()));
        {
            let collected = events.clone();
            let _ = window.dispatch_new_events(|event| {
                if matches!(
                    event,
                    WinitEvent::Focus(_) | WinitEvent::Input(_) | WinitEvent::CloseRequested
                ) {
                    collected.lock().unwrap().push(event);
                }
            });
        }
        let mut close = false;
        for event in events.lock().unwrap().drain(..) {
            if matches!(event, WinitEvent::CloseRequested) {
                close = true;
            }
            apply_winit_event(&mut state, event, Some(&start));
        }
        if close {
            break;
        }

        if let Some(fd) = key_pipe {
            use std::io::ErrorKind;
            let mut file = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
            let mut bytes = [0u8; 2];
            match file.read(&mut bytes) {
                Ok(2) => {
                    dispatch_evdev_key(
                        &mut state,
                        bytes[0] as u32,
                        if bytes[1] == 1 {
                            KeyState::Pressed
                        } else {
                            KeyState::Released
                        },
                        start.elapsed().as_millis() as u32,
                    );
                    render_pending = true;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                _ => key_pipe = None,
            }
        }

        let was_trusted = state.shell.trusted_identity().is_some();
        state.drain_disconnects();
        if headless {
            let child_exited = {
                let mut guard = launcher.lock().unwrap();
                guard
                    .as_mut()
                    .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))))
            };
            if child_exited {
                state.clear_launcher();
                *launcher.lock().unwrap() = None;
            }
        }
        if was_trusted && state.shell.trusted_identity().is_none() {
            println!("LAUNCHER_CLEARED focus={}", state.keyboard_focus_is_launcher());
        }

        if !headless {
            let size = backend.window_size();
            if size != output_size && size.w > 0 && size.h > 0 {
                output_size = size;
                state.configure_output((size.w as u32, size.h as u32), 60_000);
                render_pending = true;
            }
        }

        let now = Instant::now();
        let idle = now.duration_since(last_frame) >= Duration::from_millis(33);
        let surfaces = state.mapped_surfaces();
        if !headless && (render_pending || idle) {
            let size = backend.window_size();
            let damage = Rectangle::from_size(size);
            if render_and_submit(&mut backend, &surfaces, size, damage) {
                last_frame = now;
                render_pending = false;
                if let Some(pixel) = eligible_launcher_pixel(&state, &surfaces) {
                    println!(
                        "HOST_LAUNCHER_PRESENTED pixel={:02x}{:02x}{:02x}{:02x}",
                        pixel[0], pixel[1], pixel[2], pixel[3]
                    );
                }
            }
        }
        if state.tick() > 0 {
            render_pending = true;
        }
        if headless {
            if let Some(pixel) = state.sample_pixel {
                println!(
                    "COMPOSITOR_FRAME_RENDERED pixel={:02x}{:02x}{:02x}{:02x}",
                    pixel[0], pixel[1], pixel[2], pixel[3]
                );
            } else {
                println!("COMPOSITOR_FRAME_RENDERED");
            }
        } else if let Some(pixel) = state.sample_pixel {
            let emitted = if eligible_launcher_pixel(&state, &surfaces).is_some() {
                pixel == state.launcher_sample_pixel.unwrap_or([0; 4])
            } else {
                !state.is_kiosk()
            };
            if emitted {
                println!(
                    "COMPOSITOR_FRAME_RENDERED pixel={:02x}{:02x}{:02x}{:02x}",
                    pixel[0], pixel[1], pixel[2], pixel[3]
                );
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    reap_launcher(&launcher);
}

fn start_shutdown_watchdog(launcher: Arc<Mutex<Option<Child>>>) {
    std::thread::spawn(move || loop {
        if TERMINATE.load(Ordering::SeqCst) {
            reap_launcher(&launcher);
            let _ = std::io::stdout().flush();
            unsafe {
                _exit(0);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    });
}

fn reap_launcher(launcher: &Mutex<Option<Child>>) {
    let mut guard = launcher.lock().unwrap();
    let Some(child) = guard.as_mut() else {
        return;
    };
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                println!(
                    "LAUNCHER_REAPED signal={} code={}",
                    status.signal().unwrap_or(0),
                    status.code().unwrap_or(-1)
                );
                break;
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                match child.wait() {
                    Ok(status) => println!(
                        "LAUNCHER_REAPED signal={} code={}",
                        status.signal().unwrap_or(0),
                        status.code().unwrap_or(-1)
                    ),
                    Err(error) => println!("LAUNCHER_REAP_FAILED {error}"),
                }
                break;
            }
        }
    }
    *guard = None;
}

fn render_and_submit(
    backend: &mut winit::WinitGraphicsBackend<GlesRenderer>,
    surfaces: &[WlSurface],
    size: Size<i32, Physical>,
    damage: Rectangle<i32, Physical>,
) -> bool {
    let finished = {
        let Ok((renderer, mut framebuffer)) = backend.bind() else {
            return false;
        };
        use smithay::backend::renderer::{Color32F, Frame, Renderer};
        let elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> = surfaces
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
        let Ok(mut frame) =
            renderer.render(&mut framebuffer, size, smithay::utils::Transform::Flipped180)
        else {
            return false;
        };
        let _ = frame.clear(Color32F::new(0.06, 0.0, 0.12, 1.0), &[damage]);
        let _ = draw_render_elements(&mut frame, 1.0, &elements, &[damage]);
        frame.finish().is_ok()
    };
    finished && backend.submit(Some(&[damage])).is_ok()
}

fn eligible_launcher_pixel(state: &AlboxState, surfaces: &[WlSurface]) -> Option<[u8; 4]> {
    let pixel = state.launcher_sample_pixel?;
    if (pixel[0] == 0 && pixel[1] == 0 && pixel[2] == 0) || pixel[3] == 0 {
        return None;
    }
    surfaces
        .iter()
        .any(|surface| surface.alive() && state.shell.is_launcher_surface(surface))
        .then_some(pixel)
}

fn apply_winit_event(state: &mut AlboxState, event: WinitEvent, start: Option<&Instant>) {
    match event {
        WinitEvent::Input(InputEvent::Keyboard { event }) => {
            let code = event.key_code().raw() - 8;
            let time = start.map(|s| s.elapsed().as_millis() as u32).unwrap_or(0);
            dispatch_evdev_key(state, code, event.state(), time);
        }
        WinitEvent::Focus(false) => state.set_host_focus_gate(Some(false)),
        WinitEvent::Focus(true) => state.set_host_focus_gate(Some(true)),
        _ => {}
    }
}

fn spawn_launcher(
    runtime: &RuntimeDir,
    socket_name: &str,
    display: &Display<AlboxState>,
    state: &mut AlboxState,
) -> Option<Child> {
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
                if child_fd != 3 {
                    if dup2(child_fd, 3) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    close(child_fd);
                }
                Ok(())
            })
            .spawn()
            .expect("spawn launcher")
    };
    let client = display
        .handle()
        .insert_client(client_stream, Arc::new(state.client_state()))
        .expect("insert launcher client");
    state.trust_launcher(client.id());
    println!("LAUNCHER_SPAWNED pid={}", child.id());
    Some(child)
}

fn shell_words(value: &OsString) -> Vec<OsString> {
    value
        .to_string_lossy()
        .split_whitespace()
        .map(OsString::from)
        .collect()
}
