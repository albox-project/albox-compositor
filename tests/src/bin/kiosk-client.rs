use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use wayland_client::protocol::wl_callback::WlCallback;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_keyboard::WlKeyboard;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::xdg::shell::client::xdg_surface::XdgSurface;
use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;
use wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase;

#[derive(Default)]
struct App {
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    wm_base: Option<XdgWmBase>,
    seat: Option<WlSeat>,
    keyboard: Option<WlKeyboard>,
    configured: Arc<AtomicBool>,
    /// Last xdg_toplevel.configure: (width, height, fullscreen).
    toplevel_config: Option<(i32, i32, bool)>,
    framed: Arc<AtomicBool>,
    enters: Arc<AtomicUsize>,
    leaves: Arc<AtomicUsize>,
    up_pressed: Arc<AtomicBool>,
    enter_pressed: Arc<AtomicBool>,
    back_pressed: Arc<AtomicBool>,
    all_keys: Arc<std::sync::Mutex<Vec<u32>>>,
}

impl Dispatch<WlRegistry, ()> for App {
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
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()))
                }
                "wl_shm" => state.shm = Some(registry.bind(name, version.min(2), qh, ())),
                "xdg_wm_base" => state.wm_base = Some(registry.bind(name, version.min(3), qh, ())),
                "wl_seat" => state.seat = Some(registry.bind(name, version.min(7), qh, ())),
                _ => {}
            }
        }
    }
}

macro_rules! noop_dispatch {
    ($ty:ty) => {
        impl Dispatch<$ty, ()> for App {
            fn event(
                _state: &mut Self,
                _proxy: &$ty,
                _event: <$ty as wayland_client::Proxy>::Event,
                _data: &(),
                _conn: &Connection,
                _qh: &QueueHandle<Self>,
            ) {
            }
        }
    };
}

noop_dispatch!(WlCompositor);
noop_dispatch!(WlShm);
noop_dispatch!(WlShmPool);
noop_dispatch!(wayland_client::protocol::wl_buffer::WlBuffer);
noop_dispatch!(wayland_client::protocol::wl_surface::WlSurface);

impl Dispatch<XdgToplevel, ()> for App {
    fn event(
        state: &mut Self,
        _proxy: &XdgToplevel,
        event: <XdgToplevel as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use wayland_protocols::xdg::shell::client::xdg_toplevel::{Event, State};
        if let Event::Configure {
            width,
            height,
            states,
        } = event
        {
            let fullscreen = states
                .chunks_exact(4)
                .any(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]) == State::Fullscreen as u32);
            state.toplevel_config = Some((width, height, fullscreen));
        }
    }
}

impl Dispatch<WlCallback, ()> for App {
    fn event(
        state: &mut Self,
        _callback: &WlCallback,
        _event: wayland_client::protocol::wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        state.framed.store(true, Ordering::SeqCst);
    }
}

impl Dispatch<WlSeat, ()> for App {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wayland_client::protocol::wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if matches!(
            event,
            wayland_client::protocol::wl_seat::Event::Capabilities { .. }
        ) && state.keyboard.is_none()
        {
            state.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<WlKeyboard, ()> for App {
    fn event(
        state: &mut Self,
        _keyboard: &WlKeyboard,
        event: wayland_client::protocol::wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_keyboard::{Event, KeyState};
        match event {
            Event::Enter { .. } => {
                state.enters.fetch_add(1, Ordering::SeqCst);
                println!("CLIENT_KEYBOARD_ENTER");
            }
            Event::Leave { .. } => {
                state.leaves.fetch_add(1, Ordering::SeqCst);
                println!("CLIENT_KEYBOARD_LEAVE");
            }
            Event::Key {
                key,
                state: WEnum::Value(KeyState::Pressed),
                ..
            } => {
                state.all_keys.lock().unwrap().push(key);
                println!("CLIENT_KEY_PRESSED {}", key);
                match key {
                    103 => state.up_pressed.store(true, Ordering::SeqCst),
                    28 => state.enter_pressed.store(true, Ordering::SeqCst),
                    1 => state.back_pressed.store(true, Ordering::SeqCst),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgWmBase, ()> for App {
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

impl Dispatch<XdgSurface, ()> for App {
    fn event(
        state: &mut Self,
        surface: &XdgSurface,
        event: wayland_protocols::xdg::shell::client::xdg_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wayland_protocols::xdg::shell::client::xdg_surface::Event::Configure { serial } =
            event
        {
            state.configured.store(true, Ordering::SeqCst);
            println!("CLIENT_CONFIGURED");
            surface.ack_configure(serial);
        }
    }
}

fn step(conn: &Connection, queue: &mut EventQueue<App>, app: &mut App) {
    let _ = conn.flush();
    if let Some(guard) = conn.prepare_read() {
        let _ = guard.read();
    }
    let _ = queue.dispatch_pending(app);
}

fn main() {
    let conn = Connection::connect_to_env().expect("connect to compositor");
    let mut queue: EventQueue<App> = conn.new_event_queue();
    let mut app = App::default();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    for _ in 0..2000 {
        step(&conn, &mut queue, &mut app);
        if app.compositor.is_some()
            && app.shm.is_some()
            && app.wm_base.is_some()
            && app.seat.is_some()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // wl_seat.capabilities creates the keyboard (single wl_keyboard).
    let qh = queue.handle();
    let surface = app
        .compositor
        .clone()
        .expect("wl_compositor")
        .create_surface(&qh, ());
    let xdg_surface = app
        .wm_base
        .clone()
        .expect("xdg_wm_base")
        .get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_title("albox launcher".into());
    for _ in 0..2000 {
        step(&conn, &mut queue, &mut app);
        if app.configured.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    let (width, height) = match app.toplevel_config {
        Some((w, h, true)) if w > 0 && h > 0 => (w, h),
        other => {
            eprintln!("kiosk client: no positive fullscreen configure: {other:?}");
            std::process::exit(1);
        }
    };
    println!("CLIENT_FULLSCREEN_SIZE width={width} height={height}");
    xdg_surface.set_window_geometry(0, 0, width, height);

    let mut file = tempfile::tempfile().unwrap();
    use std::io::Write;
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..width * height {
        pixels.extend_from_slice(&[0x00, 0xff, 0x40, 0xff]);
    }
    file.write_all(&pixels).unwrap();
    let qh = queue.handle();
    let pool =
        app.shm
            .clone()
            .expect("wl_shm")
            .create_pool(file.as_fd(), width * height * 4, &qh, ());
    let buffer = pool.create_buffer(
        0,
        width,
        height,
        width * 4,
        wayland_client::protocol::wl_shm::Format::Argb8888,
        &qh,
        (),
    );
    surface.attach(Some(&buffer), 0, 0);
    let _callback = surface.frame(&qh, ());
    surface.commit();
    println!("CLIENT_BUFFER_COMMITTED width={width} height={height}");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        step(&conn, &mut queue, &mut app);
        if app.framed.load(Ordering::SeqCst)
            && app.enters.load(Ordering::SeqCst) > 0
            && app.up_pressed.load(Ordering::SeqCst)
            && app.enter_pressed.load(Ordering::SeqCst)
            && app.back_pressed.load(Ordering::SeqCst)
        {
            println!("KIOSK_CLIENT_OK");
            return;
        }
        if app.leaves.load(Ordering::SeqCst) > 0 {
            eprintln!("kiosk client lost keyboard focus before completing checks");
            std::process::exit(1);
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    eprintln!(
        "kiosk client timed out: enters={} leaves={} keys={:?}",
        app.enters.load(Ordering::SeqCst),
        app.leaves.load(Ordering::SeqCst),
        app.all_keys.lock().unwrap()
    );
    std::process::exit(1);
}
