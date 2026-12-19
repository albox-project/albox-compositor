use std::env;
use std::fs::File;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::shell_element::{ErrorLayer, ShellElement};
use crate::control::Control;
use crate::launcher::{self, Config, Supervisor, SOCKET_NAME, TERMINATE};
use albox_compositor_core::{AlboxState, ClientState, RuntimeDir, SharedState};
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

extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

const F_GETFL: i32 = 3;
const F_SETFL: i32 = 4;
const O_NONBLOCK: i32 = 2048;

pub fn run(config: Config) {
    let runtime = RuntimeDir::prepare().expect("runtime dir");
    // Managed mode has no public socket: every client is minted over the control socket.
    let managed = config.control.is_some();
    let listener = (!managed).then(|| runtime.socket(SOCKET_NAME).expect("wayland socket"));
    let mut control = config.control.as_ref().map(|control| {
        Control::bind(control).unwrap_or_else(|error| {
            eprintln!("CONTROL_BIND_FATAL {error}");
            std::process::exit(1);
        })
    });
    if let Some(control) = &control {
        println!("MANAGED_MODE public_socket=off epoch={}", control.epoch());
    }

    let mut display: Display<AlboxState> = Display::new().expect("display");
    let shared = SharedState::new();
    let client_state = ClientState::default();
    let disconnects = client_state.disconnects.clone();
    let mut state = AlboxState::new(&display.handle(), shared.clone());
    state.disconnects = disconnects;
    launcher::arm_recovery(&mut state, config.recovery);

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
    let mut supervisor = Supervisor::new(config.apps, runtime.path());
    supervisor.tick(&mut display.handle(), &mut state);

    let mut clients = Vec::new();
    let mut error_layer = ErrorLayer::default();
    let mut render_pending = true;
    let mut last_frame = Instant::now() - Duration::from_secs(1);
    loop {
        if let Some(control) = control.as_mut() {
            control.pump(&mut display.handle(), &mut state);
        }
        if let Some(Ok(Some(stream))) = listener.as_ref().map(|l| l.accept()) {
            if let Ok(client) = display
                .handle()
                .insert_client(stream, Arc::new(state.client_state()))
            {
                if launcher::trust_first_client(
                    env::var_os("ALBOX_TRUST_FIRST_CLIENT").is_some(),
                    supervisor.managed(),
                    state.shell.trusted_identity().is_some(),
                ) {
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
                // Headless is a diagnostic mode: the parent window's focus must not gate the launcher.
                if matches!(event, WinitEvent::Focus(_)) && headless {
                    return;
                }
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
        if close || TERMINATE.load(Ordering::SeqCst) {
            break;
        }

        if let Some(fd) = key_pipe {
            use std::io::ErrorKind;
            let mut file = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
            let mut bytes = [0u8; 2];
            match file.read(&mut bytes) {
                Ok(2) => {
                    launcher::dispatch_key(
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
        supervisor.tick(&mut display.handle(), &mut state);
        if was_trusted && state.shell.trusted_identity().is_none() {
            println!(
                "LAUNCHER_CLEARED focus={}",
                state.keyboard_focus_is_launcher()
            );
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
            let app_snapshot = state.selected_app_snapshot();
            let (submitted, app_rendered) = render_and_submit(
                &mut backend,
                &surfaces,
                &state,
                &mut error_layer,
                size,
                damage,
            );
            if submitted {
                if app_rendered {
                    if let Some((surface, _, epoch)) = app_snapshot {
                        state.app_presented(&surface, epoch);
                    }
                }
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

    supervisor.reap_all();
}

fn render_and_submit(
    backend: &mut winit::WinitGraphicsBackend<GlesRenderer>,
    surfaces: &[WlSurface],
    state: &AlboxState,
    error_layer: &mut ErrorLayer,
    size: Size<i32, Physical>,
    damage: Rectangle<i32, Physical>,
) -> (bool, bool) {
    let (finished, app_rendered) = {
        let Ok((renderer, mut framebuffer)) = backend.bind() else {
            return (false, false);
        };
        use smithay::backend::renderer::{Color32F, Frame, Renderer};
        let mut app_rendered = false;
        let selected = state.selected_app_snapshot();
        let elements: Vec<ShellElement> =
            match error_layer.elements(renderer, state, (size.w, size.h)) {
                Some(error) => error,
                None => surfaces
                    .iter()
                    .flat_map(|surface| {
                        let rendered = render_elements_from_surface_tree::<
                            _,
                            WaylandSurfaceRenderElement<GlesRenderer>,
                        >(
                            renderer, surface, (0, 0), 1.0, 1.0, Kind::Unspecified
                        );
                        if !rendered.is_empty()
                            && selected
                                .as_ref()
                                .is_some_and(|(selected, _, _)| selected == surface)
                        {
                            app_rendered = true;
                        }
                        rendered
                    })
                    .map(ShellElement::from)
                    .collect(),
            };
        let Ok(mut frame) = renderer.render(
            &mut framebuffer,
            size,
            smithay::utils::Transform::Flipped180,
        ) else {
            return (false, false);
        };
        let _ = frame.clear(Color32F::new(0.06, 0.0, 0.12, 1.0), &[damage]);
        let _ = draw_render_elements(&mut frame, 1.0, &elements, &[damage]);
        (frame.finish().is_ok(), app_rendered)
    };
    (
        finished && backend.submit(Some(&[damage])).is_ok(),
        app_rendered,
    )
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
            launcher::dispatch_key(state, code, event.state(), time);
        }
        WinitEvent::Focus(false) => state.set_host_focus_gate(Some(false)),
        WinitEvent::Focus(true) => state.set_host_focus_gate(Some(true)),
        _ => {}
    }
}
