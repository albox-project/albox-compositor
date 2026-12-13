use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use albox_compositor_core::{
    AlboxState, ClientState as ServerClientState, RuntimeDir, SharedState,
};
use smithay::reexports::wayland_server::{Display, ListeningSocket, Resource};
use wayland_client::protocol::wl_callback::WlCallback;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::xdg::shell::client::xdg_surface::XdgSurface;
use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;
use wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase;

#[derive(Default, Debug)]
struct Observed {
    configured: bool,
    ack_serial: Option<u32>,
    frame_done: bool,
    buffer_destroyed: bool,
}

#[derive(Default)]
struct ClientStateData {
    observed: Arc<Mutex<Observed>>,
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    wm_base: Option<XdgWmBase>,
}

impl Dispatch<WlRegistry, ()> for ClientStateData {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor =
                        Some(registry.bind::<WlCompositor, (), Self>(name, version.min(6), qh, ()))
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind::<WlShm, (), Self>(name, version.min(2), qh, ()))
                }
                "xdg_wm_base" => {
                    state.wm_base =
                        Some(registry.bind::<XdgWmBase, (), Self>(name, version.min(3), qh, ()))
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<WlCompositor, ()> for ClientStateData {
    fn event(
        _state: &mut Self,
        _proxy: &WlCompositor,
        _event: wayland_client::protocol::wl_compositor::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShm, ()> for ClientStateData {
    fn event(
        _state: &mut Self,
        _shm: &WlShm,
        _event: wayland_client::protocol::wl_shm::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShmPool, ()> for ClientStateData {
    fn event(
        _state: &mut Self,
        _proxy: &WlShmPool,
        _event: wayland_client::protocol::wl_shm_pool::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wayland_client::protocol::wl_buffer::WlBuffer, ()> for ClientStateData {
    fn event(
        state: &mut Self,
        _proxy: &wayland_client::protocol::wl_buffer::WlBuffer,
        event: wayland_client::protocol::wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if matches!(event, wayland_client::protocol::wl_buffer::Event::Release) {
            state.observed.lock().unwrap().buffer_destroyed = true;
        }
    }
}

impl Dispatch<wayland_client::protocol::wl_surface::WlSurface, ()> for ClientStateData {
    fn event(
        _state: &mut Self,
        _surface: &wayland_client::protocol::wl_surface::WlSurface,
        _event: wayland_client::protocol::wl_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlCallback, ()> for ClientStateData {
    fn event(
        state: &mut Self,
        _callback: &WlCallback,
        event: wayland_client::protocol::wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if matches!(
            event,
            wayland_client::protocol::wl_callback::Event::Done { .. }
        ) {
            state.observed.lock().unwrap().frame_done = true;
        }
    }
}

impl Dispatch<XdgWmBase, ()> for ClientStateData {
    fn event(
        _state: &mut Self,
        wm_base: &XdgWmBase,
        event: wayland_protocols::xdg::shell::client::xdg_wm_base::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wayland_protocols::xdg::shell::client::xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for ClientStateData {
    fn event(
        state: &mut Self,
        _surface: &XdgSurface,
        event: wayland_protocols::xdg::shell::client::xdg_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wayland_protocols::xdg::shell::client::xdg_surface::Event::Configure { serial } =
            event
        {
            let mut observed = state.observed.lock().unwrap();
            observed.configured = true;
            observed.ack_serial = Some(serial);
        }
    }
}

impl Dispatch<XdgToplevel, ()> for ClientStateData {
    fn event(
        _state: &mut Self,
        _toplevel: &XdgToplevel,
        _event: wayland_protocols::xdg::shell::client::xdg_toplevel::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

struct ShmFile(std::fs::File);

fn pump_server(
    display: &mut Display<AlboxState>,
    state: &mut AlboxState,
    listener: &ListeningSocket,
    ticks: usize,
) {
    for _ in 0..ticks {
        if let Ok(Some(stream)) = listener.accept() {
            let _ = display
                .handle()
                .insert_client(stream, Arc::new(ServerClientState::default()));
        }
        let _ = display.dispatch_clients(state);
        let _ = display.flush_clients();
        state.tick();
        let _ = display.flush_clients();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn xdg_configure_ack_commit_render_frame_cleanup() {
    let runtime = RuntimeDir::prepare().unwrap();
    let listener = runtime.socket("albox-test-0").unwrap();
    let mut display: Display<AlboxState> = Display::new().unwrap();
    let shared = SharedState::new();
    let mut state = AlboxState::new(&display.handle(), shared.clone());

    let socket_path = runtime.path().join("albox-test-0");
    let stream = UnixStream::connect(&socket_path).unwrap();
    let conn = Connection::from_socket(stream).unwrap();
    let observed = Arc::new(Mutex::new(Observed::default()));
    let mut queue: EventQueue<ClientStateData> = conn.new_event_queue();
    let mut client = ClientStateData {
        observed: observed.clone(),
        ..Default::default()
    };

    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    for _ in 0..30 {
        conn.flush().unwrap();
        pump_server(&mut display, &mut state, &listener, 2);
        if let Some(guard) = conn.prepare_read() {
            let _ = guard.read();
        }
        queue.dispatch_pending(&mut client).unwrap();
        if client.compositor.is_some() && client.shm.is_some() && client.wm_base.is_some() {
            break;
        }
    }
    let compositor = client.compositor.clone().expect("wl_compositor global");
    let shm = client.shm.clone().expect("wl_shm global");
    let wm_base = client.wm_base.clone().expect("xdg_wm_base global");

    let qh = queue.handle();
    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    xdg_surface.set_window_geometry(0, 0, 64, 64);
    toplevel.set_title("smoke".into());

    for _ in 0..30 {
        conn.flush().unwrap();
        pump_server(&mut display, &mut state, &listener, 2);
        if let Some(guard) = conn.prepare_read() {
            let _ = guard.read();
        }
        queue.dispatch_pending(&mut client).unwrap();
        if observed.lock().unwrap().ack_serial.is_some() {
            break;
        }
    }
    let serial = observed
        .lock()
        .unwrap()
        .ack_serial
        .expect("initial configure serial");
    xdg_surface.ack_configure(serial);

    let mut file = ShmFile(tempfile::tempfile().unwrap());
    let pixels = vec![0x00u8, 0xff, 0x40, 0xff];
    let mut contents = Vec::with_capacity(64 * 64 * 4);
    for _ in 0..64 * 64 {
        contents.extend_from_slice(&pixels);
    }
    std::io::Write::write_all(&mut file.0, &contents).unwrap();
    let qh = queue.handle();
    let pool = shm.create_pool(file.0.as_fd(), 64 * 64 * 4, &qh, ());
    let buffer = pool.create_buffer(
        0,
        64,
        64,
        64 * 4,
        wayland_client::protocol::wl_shm::Format::Argb8888,
        &qh,
        (),
    );
    surface.attach(Some(&buffer), 0, 0);
    let _callback = surface.frame(&qh, ());
    surface.commit();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !observed.lock().unwrap().frame_done && Instant::now() < deadline {
        conn.flush().unwrap();
        pump_server(&mut display, &mut state, &listener, 1);
        if let Some(guard) = conn.prepare_read() {
            let _ = guard.read();
        }
        queue.dispatch_pending(&mut client).unwrap();
    }

    let seen = observed.lock().unwrap();
    let server_events = state.events.clone();
    assert!(
        seen.configured,
        "client received xdg configure before attach"
    );
    assert!(
        seen.frame_done,
        "client received frame callback after render tick"
    );
    assert!(
        server_events.iter().any(|event| event == "commit"),
        "server saw wl_surface.commit"
    );
    assert!(
        server_events.iter().any(|event| event == "frame"),
        "server rendered a frame"
    );
    assert_eq!(
        state.sample_pixel,
        Some([0x00, 0xff, 0x40, 0xff]),
        "compositor sampled the nonblank shm pixel"
    );
    drop(seen);

    drop(_callback);
    drop(buffer);
    drop(pool);
    toplevel.destroy();
    xdg_surface.destroy();
    surface.destroy();
    conn.flush().unwrap();
    pump_server(&mut display, &mut state, &listener, 10);
    if let Some(guard) = conn.prepare_read() {
        let _ = guard.read();
    }
    queue.dispatch_pending(&mut client).unwrap();
    assert!(
        state.mapped.iter().all(|surface| !surface.is_alive()),
        "mapped surfaces cleaned up after client destroy"
    );
}
