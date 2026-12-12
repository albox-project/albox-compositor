use std::sync::Arc;

use albox_compositor_core::{AlboxState, ClientState, RuntimeDir, SharedState};
use smithay::backend::renderer::element::surface::{render_elements_from_surface_tree, WaylandSurfaceRenderElement};
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::draw_render_elements;
use smithay::backend::winit;
use smithay::reexports::wayland_server::Display;
use smithay::utils::Rectangle;

pub fn run() {
    let runtime = RuntimeDir::prepare().expect("runtime dir");
    let socket_name = "albox-compositor-0";
    let listener = runtime.socket(socket_name).expect("wayland socket");

    let mut display: Display<AlboxState> = Display::new().expect("display");
    let mut state = AlboxState::new(&display.handle(), SharedState::new());
    let (mut backend, mut window) = winit::init::<GlesRenderer>().expect("winit backend");

    let mut clients = Vec::new();
    loop {
        let _ = window.dispatch_new_events(|_event| {});

        let size = backend.window_size();
        let damage = Rectangle::from_size(size);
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
            if let Ok(mut frame) = renderer.render(&mut framebuffer, size, smithay::utils::Transform::Flipped180) {
                let _ = frame.clear(Color32F::new(0.06, 0.0, 0.12, 1.0), &[damage]);
                let _ = draw_render_elements(&mut frame, 1.0, &elements, &[damage]);
                let _ = frame.finish();
            }
        }
        let _ = backend.submit(Some(&[damage]));
        if state.tick() > 0 {
            if let Some(pixel) = state.sample_pixel {
                println!("COMPOSITOR_FRAME_RENDERED pixel={:02x}{:02x}{:02x}{:02x}", pixel[0], pixel[1], pixel[2], pixel[3]);
            } else {
                println!("COMPOSITOR_FRAME_RENDERED");
            }
        }

        if let Ok(Some(stream)) = listener.accept() {
            if let Ok(client) = display.handle().insert_client(stream, Arc::new(ClientState::default())) {
                clients.push(client);
            }
        }
        let _ = display.dispatch_clients(&mut state);
        let _ = display.flush_clients();
    }
}
