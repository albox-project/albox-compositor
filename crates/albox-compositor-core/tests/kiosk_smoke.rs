use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use albox_compositor_core::{
    dispatch_evdev_key, AlboxState, ClientState as ServerClientState, RenderGate, RenderOutcome,
    RenderTarget, RuntimeDir, SharedState, EVDEV_BACK, EVDEV_DOWN, EVDEV_ENTER, EVDEV_HOME,
    EVDEV_LEFT, EVDEV_MENU, EVDEV_RIGHT, EVDEV_UP,
};
use smithay::backend::input::KeyState;
use smithay::output::Mode;
use smithay::reexports::wayland_server::{Display, ListeningSocket, Resource};
use smithay::utils::SERIAL_COUNTER;
use wayland_client::protocol::wl_callback::WlCallback;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_keyboard::WlKeyboard;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_subcompositor::WlSubcompositor;
use wayland_client::protocol::wl_subsurface::WlSubsurface;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::xdg::shell::client::xdg_surface::XdgSurface;
use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;
use wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase;

#[derive(Default, Debug)]
struct Observed {
    configured: bool,
    /// Last xdg_toplevel.configure: (width, height, fullscreen).
    toplevel: Option<(i32, i32, bool)>,
    toplevel_configures: usize,
    ack_serial: Option<u32>,
    frame_done: bool,
    enter: usize,
    /// Keys listed as held by every wl_keyboard.enter.
    enter_keys: Vec<u32>,
    leave: usize,
    keys: Vec<(u32, u32, u32)>,
    keymap: Option<String>,
}

#[derive(Default)]
struct ClientData {
    observed: Arc<Mutex<Observed>>,
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    subcompositor: Option<WlSubcompositor>,
    wm_base: Option<XdgWmBase>,
    seat: Option<WlSeat>,
    keyboard: Option<WlKeyboard>,
}

impl Dispatch<WlRegistry, ()> for ClientData {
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
                "wl_subcompositor" => state.subcompositor = Some(registry.bind(name, 1, qh, ())),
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
        impl Dispatch<$ty, ()> for ClientData {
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
noop_dispatch!(WlSubcompositor);
noop_dispatch!(WlSubsurface);
noop_dispatch!(WlShm);
noop_dispatch!(WlShmPool);
noop_dispatch!(wayland_client::protocol::wl_buffer::WlBuffer);
noop_dispatch!(wayland_client::protocol::wl_surface::WlSurface);

impl Dispatch<WlCallback, ()> for ClientData {
    fn event(
        state: &mut Self,
        _callback: &WlCallback,
        _event: wayland_client::protocol::wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        state.observed.lock().unwrap().frame_done = true;
    }
}

impl Dispatch<WlSeat, ()> for ClientData {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wayland_client::protocol::wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_seat::Event::Capabilities { .. } = event {
            if state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<WlKeyboard, ()> for ClientData {
    fn event(
        state: &mut Self,
        _keyboard: &WlKeyboard,
        event: wayland_client::protocol::wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_keyboard::Event;
        let mut observed = state.observed.lock().unwrap();
        match event {
            Event::Enter { keys, .. } => {
                observed.enter += 1;
                observed.enter_keys.extend(
                    keys.chunks_exact(4)
                        .map(|c| u32::from_ne_bytes(c.try_into().unwrap())),
                );
            }
            Event::Leave { .. } => observed.leave += 1,
            Event::Key {
                key, state, time, ..
            } => {
                let pressed = match state {
                    wayland_client::WEnum::Value(
                        wayland_client::protocol::wl_keyboard::KeyState::Pressed,
                    ) => 1,
                    _ => 0,
                };
                observed.keys.push((key, pressed, time));
            }
            Event::Keymap { format, fd, size } => {
                if format
                    == wayland_client::WEnum::Value(
                        wayland_client::protocol::wl_keyboard::KeymapFormat::XkbV1,
                    )
                {
                    use std::os::unix::fs::FileExt;
                    let file = std::fs::File::from(fd);
                    let mut bytes = vec![0u8; size as usize];
                    file.read_exact_at(&mut bytes, 0)
                        .expect("read wl_keyboard keymap");
                    while bytes.last() == Some(&0) {
                        bytes.pop();
                    }
                    let keymap_str = String::from_utf8(bytes).expect("utf-8 wl_keyboard keymap");
                    observed.keymap = Some(keymap_str);
                }
            }
            Event::Modifiers { .. } | Event::RepeatInfo { .. } => {}
            _ => {}
        }
    }
}

impl Dispatch<XdgToplevel, ()> for ClientData {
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
            let mut observed = state.observed.lock().unwrap();
            observed.toplevel = Some((width, height, fullscreen));
            observed.toplevel_configures += 1;
        }
    }
}

impl Dispatch<XdgWmBase, ()> for ClientData {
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

impl Dispatch<XdgSurface, ()> for ClientData {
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
            let mut observed = state.observed.lock().unwrap();
            observed.configured = true;
            observed.ack_serial = Some(serial);
            surface.ack_configure(serial);
        }
    }
}

struct Harness {
    runtime: RuntimeDir,
    socket_name: String,
    listener: ListeningSocket,
    display: Display<AlboxState>,
    state: AlboxState,
    client_states: Vec<Arc<ServerClientState>>,
    trust_pending: bool,
    label_pending: Option<String>,
}

impl Harness {
    fn new(name: &str) -> Self {
        let runtime = RuntimeDir::prepare().unwrap();
        let unique = format!("{}-{}", name, std::process::id());
        let listener = runtime.socket(&unique).unwrap();
        let display: Display<AlboxState> = Display::new().unwrap();
        let shared = SharedState::new();
        let state = AlboxState::new(&display.handle(), shared);
        Self {
            runtime,
            socket_name: unique,
            listener,
            display,
            state,
            client_states: Vec::new(),
            trust_pending: false,
            label_pending: None,
        }
    }

    fn trust_next(&mut self, trusted: bool) {
        self.trust_pending = trusted;
    }

    /// Label the next accepted client, as the control socket does for minted apps.
    fn label_next(&mut self, label: &str) {
        self.label_pending = Some(label.to_owned());
    }

    fn pump(&mut self, ticks: usize) {
        for _ in 0..ticks {
            if let Ok(Some(stream)) = self.listener.accept() {
                let cs = Arc::new(ServerClientState {
                    disconnects: self.state.disconnects.clone(),
                    ..Default::default()
                });
                let client = self
                    .display
                    .handle()
                    .insert_client(stream, cs.clone())
                    .unwrap();
                if self.trust_pending {
                    self.state.trust_launcher(client.id());
                    self.trust_pending = false;
                }
                if let Some(label) = self.label_pending.take() {
                    self.state.label_client(client.id(), label);
                }
                self.client_states.push(cs);
            }
            let _ = self.display.dispatch_clients(&mut self.state);
            self.state.drain_disconnects();
            self.state.tick();
            let _ = self.display.flush_clients();
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

struct SurfaceClient {
    conn: Connection,
    queue: EventQueue<ClientData>,
    data: ClientData,
    observed: Arc<Mutex<Observed>>,
    surface: Option<wayland_client::protocol::wl_surface::WlSurface>,
}

impl SurfaceClient {
    fn connect(harness: &mut Harness) -> Self {
        let socket_path = harness.runtime.path().join(&harness.socket_name);
        let stream = wait_connect(&socket_path);
        let conn = Connection::from_socket(stream).unwrap();
        let mut queue: EventQueue<ClientData> = conn.new_event_queue();
        let mut data = ClientData::default();
        let observed = data.observed.clone();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());
        for _ in 0..100 {
            Self::step(&conn, &mut queue, &mut data);
            harness.pump(1);
            if data.compositor.is_some()
                && data.shm.is_some()
                && data.wm_base.is_some()
                && data.seat.is_some()
                && data.keyboard.is_some()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(data.keyboard.is_some(), "wl_keyboard");
        Self {
            conn,
            queue,
            data,
            observed,
            surface: None,
        }
    }

    fn init_surfaces(&mut self, harness: &mut Harness, title: &str) {
        self.observed.lock().unwrap().ack_serial = None;
        let qh = self.queue.handle();
        let surface = self
            .data
            .compositor
            .clone()
            .expect("wl_compositor")
            .create_surface(&qh, ());
        let xdg_surface = self
            .data
            .wm_base
            .clone()
            .expect("xdg_wm_base")
            .get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        xdg_surface.set_window_geometry(0, 0, 64, 64);
        toplevel.set_title(title.into());
        // winit-style handshake: empty initial commit before the configure.
        surface.commit();
        for _ in 0..100 {
            Self::step(&self.conn, &mut self.queue, &mut self.data);
            harness.pump(1);
            if self.observed.lock().unwrap().ack_serial.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut file = tempfile::tempfile().unwrap();
        use std::io::Write;
        let contents = vec![0x00u8, 0xff, 0x40, 0xff];
        let mut pixels = Vec::with_capacity(64 * 64 * 4);
        for _ in 0..64 * 64 {
            pixels.extend_from_slice(&contents);
        }
        file.write_all(&pixels).unwrap();
        let qh = self.queue.handle();
        let pool =
            self.data
                .shm
                .clone()
                .expect("wl_shm")
                .create_pool(file.as_fd(), 64 * 64 * 4, &qh, ());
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
        self.surface = Some(surface);
    }

    fn commit_buffer(&mut self, width: i32, height: i32) {
        use std::io::Write;
        let qh = self.queue.handle();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&vec![0x40u8; (width * height * 4) as usize])
            .unwrap();
        let pool = self.data.shm.clone().expect("wl_shm").create_pool(
            file.as_fd(),
            width * height * 4,
            &qh,
            (),
        );
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            width * 4,
            wayland_client::protocol::wl_shm::Format::Argb8888,
            &qh,
            (),
        );
        let surface = self.surface.as_ref().expect("mapped surface");
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
    }

    fn unmap(&mut self) {
        let surface = self.surface.as_ref().expect("mapped surface");
        surface.attach(None, 0, 0);
        surface.commit();
    }

    fn step(conn: &Connection, queue: &mut EventQueue<ClientData>, data: &mut ClientData) {
        let _ = conn.flush();
        if let Some(guard) = conn.prepare_read() {
            let _ = guard.read();
        }
        let _ = queue.dispatch_pending(data);
    }

    fn dispatch(&mut self, harness: &mut Harness) {
        Self::step(&self.conn, &mut self.queue, &mut self.data);
        harness.pump(1);
    }

    fn wait_for<F: Fn(&Observed) -> bool>(&mut self, harness: &mut Harness, predicate: F) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if predicate(&self.observed.lock().unwrap()) {
                return true;
            }
            self.dispatch(harness);
            std::thread::sleep(Duration::from_millis(2));
        }
        predicate(&self.observed.lock().unwrap())
    }

    fn key(&self, code: u32) -> u32 {
        code
    }
}

fn wait_connect(path: &std::path::Path) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(stream) = UnixStream::connect(path) {
            return stream;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("socket never appeared: {}", path.display());
}

/// The pressed values of all Home events, in order, and how often an enter listed
/// Home as held. Clears both records.
fn take_home(client: &SurfaceClient) -> (Vec<u32>, usize) {
    let mut observed = client.observed.lock().unwrap();
    let events = observed
        .keys
        .iter()
        .filter(|(key, _, _)| *key == EVDEV_HOME)
        .map(|(_, pressed, _)| *pressed)
        .collect();
    let held = observed
        .enter_keys
        .iter()
        .filter(|key| **key == EVDEV_HOME)
        .count();
    observed.keys.clear();
    observed.enter_keys.clear();
    (events, held)
}

fn key_sequence(state: &mut AlboxState, codes: &[u32]) {
    for code in codes {
        dispatch_evdev_key(state, *code, KeyState::Pressed, 100);
        dispatch_evdev_key(state, *code, KeyState::Released, 110);
    }
}

#[test]
fn host_focus_gate_blocks_ack_and_home_until_focus_returns() {
    let mut harness = Harness::new("albox-host-gate-test");

    harness.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut harness);
    launcher.init_surfaces(&mut harness, "gated launcher");
    assert!(
        launcher.wait_for(&mut harness, |o| o.configured && o.enter > 0),
        "initial trusted focus"
    );

    harness.state.set_host_focus_gate(Some(false));
    for _ in 0..10 {
        launcher.dispatch(&mut harness);
    }
    let gated_enters = launcher.observed.lock().unwrap().enter;
    let leaves = launcher.observed.lock().unwrap().leave;
    assert!(leaves > 0, "Focus(false) clears keyboard focus");
    assert!(
        !harness.state.keyboard_focus_is_launcher(),
        "gated compositor must not hold launcher focus"
    );

    key_sequence(&mut harness.state, &[EVDEV_HOME, EVDEV_RIGHT]);
    for _ in 0..20 {
        launcher.dispatch(&mut harness);
    }
    let observed = launcher.observed.lock().unwrap();
    assert_eq!(
        observed.enter, gated_enters,
        "gated ACK/HOME must not refocus"
    );
    assert!(
        !observed
            .keys
            .iter()
            .any(|(key, pressed, _)| *key == launcher.key(EVDEV_RIGHT) && *pressed == 1),
        "gated keys must not reach launcher"
    );
    drop(observed);
    assert_eq!(take_home(&launcher), (vec![], 0), "gated HOME");

    harness.state.set_host_focus_gate(Some(true));
    launcher.wait_for(&mut harness, |o| o.enter > gated_enters);
    assert!(
        harness.state.keyboard_focus_is_launcher(),
        "Focus(true) restores configured trusted focus"
    );
    key_sequence(&mut harness.state, &[EVDEV_RIGHT]);
    for _ in 0..20 {
        launcher.dispatch(&mut harness);
    }
    assert!(launcher
        .observed
        .lock()
        .unwrap()
        .keys
        .iter()
        .any(|(key, pressed, _)| *key == launcher.key(EVDEV_RIGHT) && *pressed == 1));
}

#[test]
fn clear_launcher_sends_leave_to_live_client() {
    let mut harness = Harness::new("albox-clear-leave-test");
    harness.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut harness);
    launcher.init_surfaces(&mut harness, "live launcher");
    assert!(
        launcher.wait_for(&mut harness, |o| o.configured && o.enter > 0),
        "trusted launcher focus"
    );
    harness.state.clear_launcher();
    for _ in 0..10 {
        launcher.dispatch(&mut harness);
    }
    assert!(
        launcher.observed.lock().unwrap().leave > 0,
        "clear_launcher sends leave to live trusted client"
    );
}

#[test]
fn kiosk_keyboard_focus_trust_and_restart() {
    let mut harness = Harness::new("albox-kiosk-test-0");

    harness.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut harness);
    launcher.init_surfaces(&mut harness, "real launcher");
    assert!(
        launcher.wait_for(&mut harness, |o| o.configured && o.frame_done),
        "launcher configure/frame"
    );
    assert!(
        launcher.wait_for(&mut harness, |o| o.enter > 0 && o.keymap.is_some()),
        "launcher keyboard enter and keymap"
    );

    let codes = [
        EVDEV_UP,
        EVDEV_DOWN,
        EVDEV_LEFT,
        EVDEV_RIGHT,
        EVDEV_ENTER,
        EVDEV_BACK,
        EVDEV_MENU,
        EVDEV_HOME,
    ];
    let leaves = launcher.observed.lock().unwrap().leave;
    key_sequence(&mut harness.state, &codes);
    for _ in 0..30 {
        launcher.dispatch(&mut harness);
    }
    let observed = launcher.observed.lock().unwrap();
    for code in [
        EVDEV_UP,
        EVDEV_DOWN,
        EVDEV_LEFT,
        EVDEV_RIGHT,
        EVDEV_ENTER,
        EVDEV_BACK,
        EVDEV_MENU,
    ] {
        assert!(
            observed
                .keys
                .iter()
                .any(|(key, pressed, _)| *key == launcher.key(code) && *pressed == 1),
            "missing press for keycode {}",
            launcher.key(code),
        );
        assert!(
            observed
                .keys
                .iter()
                .any(|(key, pressed, _)| *key == launcher.key(code) && *pressed == 0),
            "missing release for keycode {}",
            launcher.key(code),
        );
    }
    assert_eq!(observed.leave, leaves, "HOME must not move focus");
    assert!(observed.keys.iter().all(|(_, _, time)| *time >= 100));
    {
        use smithay::input::keyboard::{keysyms, xkb};
        let keymap_str = observed
            .keymap
            .as_deref()
            .expect("captured wl_keyboard.keymap");
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let patched = xkb::Keymap::new_from_string(
            &ctx,
            keymap_str.to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("compile advertised wl_keyboard keymap");
        let patched_state = xkb::State::new(&patched);
        let menu_sym = patched_state.key_get_one_sym((EVDEV_MENU + 8).into());
        assert_eq!(
            menu_sym,
            xkb::Keysym::from(keysyms::KEY_Menu),
            "EVDEV_MENU (139) must resolve to Menu (0xff67), got {menu_sym:?}"
        );
        assert_ne!(
            menu_sym,
            xkb::Keysym::from(keysyms::KEY_XF86MenuKB),
            "EVDEV_MENU (139) must not resolve to XF86MenuKB (0x1008ff65)"
        );

        assert_eq!(
            patched_state.key_get_one_sym((EVDEV_HOME + 8).into()),
            xkb::Keysym::from(keysyms::KEY_Home),
        );

        let base =
            xkb::Keymap::new_from_names(&ctx, "", "", "", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
                .expect("compile unpatched base keymap");
        let base_state = xkb::State::new(&base);
        for code in [
            EVDEV_UP,
            EVDEV_DOWN,
            EVDEV_LEFT,
            EVDEV_RIGHT,
            EVDEV_ENTER,
            EVDEV_BACK,
            albox_compositor_core::input::EVDEV_M,
            EVDEV_HOME,
            127,
        ] {
            assert_eq!(
                patched_state.key_get_one_sym((code + 8).into()),
                base_state.key_get_one_sym((code + 8).into()),
                "keysym mismatch for unaffected evdev keycode {code}"
            );
        }
    }
    drop(observed);
    assert_eq!(take_home(&launcher), (vec![1, 0], 0), "focused launcher");

    harness.trust_next(false);
    let mut fake = SurfaceClient::connect(&mut harness);
    fake.init_surfaces(&mut harness, "real launcher");
    assert!(
        fake.wait_for(&mut harness, |o| o.configured),
        "fake client configured"
    );
    let before = fake.observed.lock().unwrap().enter;
    key_sequence(&mut harness.state, &[EVDEV_UP, EVDEV_ENTER]);
    for _ in 0..20 {
        fake.dispatch(&mut harness);
    }
    assert_eq!(
        fake.observed.lock().unwrap().enter,
        before,
        "untrusted client must not get focus"
    );
    assert!(
        fake.observed.lock().unwrap().keys.is_empty(),
        "untrusted client must not get keys"
    );
    assert_eq!(
        harness.state.mapped_surfaces().len(),
        1,
        "only launcher is rendered in kiosk"
    );
    let rendered_client = harness.state.mapped_surfaces()[0].client().unwrap().id();
    assert!(
        harness
            .state
            .shell
            .trusted_identity()
            .unwrap()
            .matches_client(&rendered_client),
        "rendered surface belongs to trusted launcher",
    );

    assert!(harness.state.keyboard_focus_is_launcher());
    dispatch_evdev_key(&mut harness.state, EVDEV_HOME, KeyState::Pressed, 100);
    drop(launcher);
    harness.pump(20);
    assert!(
        harness.state.shell.trusted_identity().is_none(),
        "launcher disconnect clears trust"
    );
    assert!(
        harness.state.mapped_surfaces().is_empty(),
        "no fallback rendering without launcher"
    );

    harness.state.clear_launcher();
    harness.trust_next(true);
    let mut relaunched = SurfaceClient::connect(&mut harness);
    relaunched.init_surfaces(&mut harness, "relaunch");
    assert!(
        relaunched.wait_for(&mut harness, |o| o.configured && o.frame_done),
        "restart configure/frame"
    );
    assert!(
        relaunched.wait_for(&mut harness, |o| o.enter > 0),
        "restart keyboard enter"
    );
    dispatch_evdev_key(&mut harness.state, EVDEV_HOME, KeyState::Released, 110);
    for _ in 0..20 {
        relaunched.dispatch(&mut harness);
        fake.dispatch(&mut harness);
    }
    assert_eq!(take_home(&relaunched), (vec![], 0), "stale release");
    assert_eq!(take_home(&fake), (vec![], 0), "stale release");
    key_sequence(&mut harness.state, &[EVDEV_HOME]);
    for _ in 0..20 {
        relaunched.dispatch(&mut harness);
    }
    assert_eq!(take_home(&relaunched), (vec![1, 0], 0), "nothing stuck");
    key_sequence(&mut harness.state, &[EVDEV_UP, EVDEV_ENTER]);
    for _ in 0..20 {
        relaunched.dispatch(&mut harness);
    }
    let observed = relaunched.observed.lock().unwrap();
    assert!(observed
        .keys
        .iter()
        .any(|(key, pressed, _)| *key == relaunched.key(EVDEV_UP) && *pressed == 1));
    assert!(observed
        .keys
        .iter()
        .any(|(key, pressed, _)| *key == relaunched.key(EVDEV_ENTER) && *pressed == 1));
}

#[test]
fn initial_empty_commit_keeps_trust_and_real_unmap_revokes_it() {
    let mut harness = Harness::new("albox-initial-commit-test");
    harness.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut harness);
    launcher.init_surfaces(&mut harness, "winit launcher");
    assert!(
        launcher.wait_for(&mut harness, |o| o.configured
            && o.frame_done
            && o.enter > 0),
        "empty initial commit must not unregister the trusted toplevel"
    );
    assert_eq!(
        harness.state.mapped_surfaces().len(),
        1,
        "rendered once mapped"
    );
    assert!(harness.state.launcher_sample_pixel.is_some());
    let events = harness.state.shared.events();
    assert!(events.iter().any(|event| event == "launcher_toplevel"));
    assert!(events.iter().any(|event| event == "launcher_buffer_mapped"));

    launcher.unmap();
    let leave = launcher.observed.lock().unwrap().leave;
    assert!(
        launcher.wait_for(&mut harness, |o| o.leave > leave),
        "unmap revokes keyboard focus"
    );
    assert!(harness.state.mapped_surfaces().is_empty());
    assert!(harness.state.launcher_sample_pixel.is_none());
    assert!(!harness.state.keyboard_focus_is_launcher());
    assert!(harness
        .state
        .shared
        .events()
        .iter()
        .any(|event| event == "launcher_buffer_unmapped"));
}

/// Size of the wl_shm buffer the server currently holds for the first mapped surface.
fn server_buffer_size(state: &AlboxState) -> Option<(i32, i32)> {
    let surface = state.mapped.first()?;
    smithay::backend::renderer::utils::with_renderer_surface_state(surface, |state| {
        state.buffer_size().map(|size| (size.w, size.h))
    })
    .flatten()
}

#[test]
fn trusted_launcher_is_configured_fullscreen_at_output_size() {
    let mut harness = Harness::new("albox-kiosk-size-0");
    harness.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut harness);
    launcher.init_surfaces(&mut harness, "real launcher");
    assert!(
        launcher.wait_for(&mut harness, |o| o.toplevel == Some((640, 360, true))),
        "initial fullscreen configure at output size"
    );
    let configures = launcher.observed.lock().unwrap().toplevel_configures;

    // Same-size focus changes and reactivation send no new configure.
    harness.state.set_host_focus_gate(Some(false));
    harness.state.set_host_focus_gate(Some(true));
    harness.state.configure_output((640, 360), 60_000);
    for _ in 0..20 {
        launcher.dispatch(&mut harness);
    }
    assert_eq!(
        launcher.observed.lock().unwrap().toplevel_configures,
        configures
    );

    // Mode change: configure re-sent, and the client's matching buffer is what the server holds.
    harness.state.configure_output((800, 600), 60_000);
    assert!(
        launcher.wait_for(&mut harness, |o| o.toplevel == Some((800, 600, true))),
        "configure re-sent on output mode change"
    );
    launcher.commit_buffer(800, 600);
    let deadline = Instant::now() + Duration::from_secs(5);
    while server_buffer_size(&harness.state) != Some((800, 600)) && Instant::now() < deadline {
        launcher.dispatch(&mut harness);
    }
    assert_eq!(server_buffer_size(&harness.state), Some((800, 600)));

    harness.state.configure_output((3840, 2160), 60_000);
    assert!(
        launcher.wait_for(&mut harness, |o| o.toplevel == Some((3840, 2160, true))),
        "4K configure"
    );

    // A client that is neither the launcher nor a labelled app gets no kiosk sizing.
    let mut fake = SurfaceClient::connect(&mut harness);
    fake.init_surfaces(&mut harness, "fake");
    assert!(
        fake.wait_for(&mut harness, |o| o.configured),
        "fake configured"
    );
    let fake_top = fake.observed.lock().unwrap().toplevel;
    assert!(
        matches!(fake_top, Some((0, 0, false)) | None),
        "untrusted toplevel sized: {fake_top:?}"
    );
}

#[test]
fn labelled_app_is_configured_fullscreen_at_output_size() {
    let mut harness = Harness::new("albox-app-size");
    harness.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut harness);
    launcher.init_surfaces(&mut harness, "launcher");
    harness.label_next("app");
    let mut app = SurfaceClient::connect(&mut harness);
    app.init_surfaces(&mut harness, "app");
    {
        let seen = app.observed.lock().unwrap();
        assert_eq!(seen.toplevel, Some((640, 360, true)), "first configure");
        assert_eq!(seen.toplevel_configures, 1, "no configure without a size");
    }

    harness.state.configure_output((800, 600), 60_000);
    for client in [&mut app, &mut launcher] {
        assert!(
            client.wait_for(&mut harness, |o| o.toplevel == Some((800, 600, true))),
            "configure re-sent on output mode change"
        );
    }
    assert_eq!(app.observed.lock().unwrap().toplevel_configures, 2);
}

#[test]
fn kiosk_layers_labelled_apps_above_launcher_and_error_hides_all() {
    let mut harness = Harness::new("albox-host-layers-test");

    harness.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut harness);
    launcher.init_surfaces(&mut harness, "launcher");
    harness.label_next("app-1");
    let mut app = SurfaceClient::connect(&mut harness);
    app.init_surfaces(&mut harness, "app");
    let mut stray = SurfaceClient::connect(&mut harness);
    stray.init_surfaces(&mut harness, "unlabelled");
    for _ in 0..20 {
        launcher.dispatch(&mut harness);
        app.dispatch(&mut harness);
        stray.dispatch(&mut harness);
    }
    assert_eq!(harness.state.mapped.len(), 3, "all three surfaces mapped");

    let shown = harness.state.mapped_surfaces();
    assert_eq!(
        shown.len(),
        1,
        "inactive apps and unlabelled windows are hidden"
    );
    assert!(harness.state.shell.is_launcher_surface(&shown[0]));
    harness.state.activate_app("app-1").unwrap();
    let shown = harness.state.mapped_surfaces();
    assert_eq!(shown.len(), 2);
    assert!(!harness.state.shell.is_launcher_surface(&shown[0]));
    assert!(harness.state.shell.is_launcher_surface(&shown[1]));
    harness.state.show_error("boom");
    assert!(harness.state.mapped_surfaces().is_empty());
    harness.state.clear_error();
    assert_eq!(harness.state.mapped_surfaces().len(), 2);
    harness.state.select_launcher();
    assert_eq!(harness.state.mapped_surfaces().len(), 1);
    println!("KIOSK_APP_LAYERING PASS");
}

#[test]
fn control_activate_exact_mapped_app() {
    let mut h = Harness::new("albox-exact-app");
    h.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut h);
    launcher.init_surfaces(&mut h, "launcher");
    h.label_next("exact");
    let mut app = SurfaceClient::connect(&mut h);
    app.init_surfaces(&mut h, "app title is not an identity");
    for _ in 0..20 {
        launcher.dispatch(&mut h);
        app.dispatch(&mut h);
    }
    assert_eq!(
        h.state.activate_app("app title is not an identity"),
        Err("app_unavailable")
    );
    assert!(h.state.activate_app("exact").is_ok());
    let (surface, _, epoch) = h.state.selected_app_snapshot().unwrap();
    assert_eq!(h.state.mapped_surfaces().first(), Some(&surface));
    assert!(h.state.keyboard_focus_is_foreground());
    assert!(!h
        .state
        .shared
        .events()
        .iter()
        .any(|e| e.starts_with("CONTROL_APP_PRESENTED")));
    h.state.queue_app_flip(1, true, false);
    h.state.complete_app_flip(1, true);
    assert!(
        !h.state
            .shared
            .events()
            .iter()
            .any(|e| e.starts_with("CONTROL_APP_PRESENTED")),
        "failed queue must not present"
    );
    h.state.queue_app_flip(2, true, true);
    h.state.complete_app_flip(3, true);
    assert!(
        !h.state
            .shared
            .events()
            .iter()
            .any(|e| e.starts_with("CONTROL_APP_PRESENTED")),
        "stale flip must not present"
    );
    h.state.queue_app_flip(4, true, true);
    h.state.complete_app_flip(4, false);
    assert!(
        !h.state
            .shared
            .events()
            .iter()
            .any(|e| e.starts_with("CONTROL_APP_PRESENTED")),
        "failed submit must not present"
    );
    h.state.queue_app_flip(5, false, true);
    h.state.complete_app_flip(5, true);
    assert!(
        !h.state
            .shared
            .events()
            .iter()
            .any(|e| e.starts_with("CONTROL_APP_PRESENTED")),
        "launcher-only frame must not present"
    );
    h.state.queue_app_flip(6, true, true);
    h.state.show_error("interruption");
    h.state.clear_error();
    h.state.complete_app_flip(6, true);
    assert!(
        !h.state
            .shared
            .events()
            .iter()
            .any(|e| e.starts_with("CONTROL_APP_PRESENTED")),
        "error/clear must cancel pending flip"
    );
    h.state.queue_app_flip(7, true, true);
    h.state.set_host_focus_gate(Some(false));
    h.state.set_host_focus_gate(Some(true));
    h.state.complete_app_flip(7, true);
    assert!(
        !h.state
            .shared
            .events()
            .iter()
            .any(|e| e.starts_with("CONTROL_APP_PRESENTED")),
        "gate resume must cancel pending flip"
    );
    h.state.queue_app_flip(71, true, true);
    h.state.select_launcher();
    h.state.complete_app_flip(71, true);
    assert!(
        !h.state
            .shared
            .events()
            .iter()
            .any(|e| e.starts_with("CONTROL_APP_PRESENTED")),
        "Home/focus switch must cancel pending flip"
    );
    h.state.activate_app("exact").unwrap();
    h.state.queue_app_flip(8, true, true);
    h.state.complete_app_flip(8, true);
    h.state.complete_app_flip(8, true);
    assert_eq!(
        h.state
            .shared
            .events()
            .iter()
            .filter(|e| *e == "CONTROL_APP_PRESENTED label=exact")
            .count(),
        1
    );
    h.state.queue_app_flip(9, true, true);
    h.state.complete_app_flip(9, true);
    assert_eq!(
        h.state
            .shared
            .events()
            .iter()
            .filter(|e| *e == "CONTROL_APP_PRESENTED label=exact")
            .count(),
        1
    );
    h.state.show_error("after-first-frame");
    h.state.clear_error();
    h.state.queue_app_flip(10, true, true);
    h.state.complete_app_flip(10, true);
    h.state.set_host_focus_gate(Some(false));
    h.state.set_host_focus_gate(Some(true));
    h.state.queue_app_flip(11, true, true);
    h.state.complete_app_flip(11, true);
    assert_eq!(
        h.state
            .shared
            .events()
            .iter()
            .filter(|e| *e == "CONTROL_APP_PRESENTED label=exact")
            .count(),
        1,
        "interruption after first presentation must not repeat marker"
    );
    assert_eq!(surface, h.state.selected_app_snapshot().unwrap().0);
    assert_ne!(epoch, h.state.selected_app_snapshot().unwrap().2);
}

#[test]
fn control_activate_rejects_two_live_toplevels_for_one_app() {
    let mut h = Harness::new("albox-multi-toplevel");
    h.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut h);
    launcher.init_surfaces(&mut h, "launcher");
    h.label_next("one");
    let mut app = SurfaceClient::connect(&mut h);
    app.init_surfaces(&mut h, "first");
    for _ in 0..12 {
        app.dispatch(&mut h);
        launcher.dispatch(&mut h);
    }
    assert!(h.state.activate_app("one").is_ok());
    h.state.select_launcher();
    let focus_count = h
        .state
        .shared
        .events()
        .iter()
        .filter(|e| *e == "CONTROL_APP_FOCUS label=one")
        .count();
    app.init_surfaces(&mut h, "second");
    for _ in 0..15 {
        app.dispatch(&mut h);
        launcher.dispatch(&mut h);
    }
    let live = h
        .state
        .xdg_shell_state
        .toplevel_surfaces()
        .iter()
        .filter(|top| top.alive() && !h.state.shell.is_launcher_surface(top.wl_surface()))
        .count();
    assert_eq!(live, 2, "one app connection owns two live xdg toplevels");
    assert_eq!(h.state.activate_app("one"), Err("app_unavailable"));
    assert!(h.state.keyboard_focus_is_launcher());
    assert_eq!(h.state.mapped_surfaces().len(), 1);
    assert_eq!(
        h.state
            .shared
            .events()
            .iter()
            .filter(|e| *e == "CONTROL_APP_FOCUS label=one")
            .count(),
        focus_count
    );
    assert!(!h
        .state
        .shared
        .events()
        .iter()
        .any(|e| e.starts_with("CONTROL_APP_PRESENTED")));
}

#[test]
fn kiosk_two_apps_home_exit_foreground_and_keys() {
    let mut h = Harness::new("albox-app-routing");
    h.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut h);
    launcher.init_surfaces(&mut h, "launcher");
    h.label_next("one");
    let mut one = SurfaceClient::connect(&mut h);
    one.init_surfaces(&mut h, "one");
    h.label_next("two");
    let mut two = SurfaceClient::connect(&mut h);
    two.init_surfaces(&mut h, "two");
    for _ in 0..25 {
        launcher.dispatch(&mut h);
        one.dispatch(&mut h);
        two.dispatch(&mut h);
    }
    assert!(h.state.keyboard_focus_is_launcher());
    assert_eq!(h.state.activate_app("unknown"), Err("app_unavailable"));
    assert_eq!(h.state.mapped_surfaces().len(), 1);
    assert!(h.state.activate_app("one").is_ok());
    assert_eq!(h.state.mapped_surfaces().len(), 2);
    assert!(h.state.keyboard_focus_is_foreground());
    assert!(!h.state.keyboard_focus_is_launcher());
    let focus_count = h
        .state
        .shared
        .events()
        .iter()
        .filter(|event| *event == "CONTROL_APP_FOCUS label=one")
        .count();
    h.state.activate_app("one").unwrap();
    assert_eq!(
        h.state
            .shared
            .events()
            .iter()
            .filter(|event| *event == "CONTROL_APP_FOCUS label=one")
            .count(),
        focus_count
    );
    press_release(&mut h.state, &[], EVDEV_RIGHT);
    press_release(&mut h.state, &[], EVDEV_ENTER);
    press_release(&mut h.state, &[], 50);
    for _ in 0..15 {
        launcher.dispatch(&mut h);
        one.dispatch(&mut h);
        two.dispatch(&mut h);
    }
    assert!(one
        .observed
        .lock()
        .unwrap()
        .keys
        .iter()
        .any(|(key, pressed, _)| *key == one.key(EVDEV_RIGHT) && *pressed == 1));
    assert!(one
        .observed
        .lock()
        .unwrap()
        .keys
        .iter()
        .any(|(key, pressed, _)| *key == one.key(EVDEV_ENTER) && *pressed == 1));
    assert!(two.observed.lock().unwrap().keys.is_empty());
    let before = one.observed.lock().unwrap().keys.len();
    press_release(&mut h.state, &[], EVDEV_HOME);
    assert!(h.state.keyboard_focus_is_launcher());
    assert_eq!(h.state.mapped_surfaces().len(), 1);
    press_release(&mut h.state, &[], 50);
    for _ in 0..12 {
        launcher.dispatch(&mut h);
        one.dispatch(&mut h);
    }
    assert_eq!(one.observed.lock().unwrap().keys.len(), before);
    assert!(launcher
        .observed
        .lock()
        .unwrap()
        .keys
        .iter()
        .any(|(key, pressed, _)| *key == launcher.key(50) && *pressed == 1));

    macro_rules! homes {
        () => {{
            for _ in 0..15 {
                launcher.dispatch(&mut h);
                one.dispatch(&mut h);
                two.dispatch(&mut h);
            }
            [take_home(&launcher), take_home(&one), take_home(&two)]
        }};
    }
    let none = || (Vec::new(), 0);
    let once = || (vec![1, 0], 0);
    let home = |state: &mut AlboxState, key_state| {
        dispatch_evdev_key(state, EVDEV_HOME, key_state, 100);
    };
    // The Home press+release above switched from app "one" and reached the launcher.
    assert_eq!(homes!(), [once(), none(), none()], "from app");
    h.state.activate_app("one").unwrap();
    home(&mut h.state, KeyState::Pressed);
    assert!(h.state.keyboard_focus_is_launcher());
    h.state.activate_app("two").unwrap();
    home(&mut h.state, KeyState::Released);
    assert_eq!(
        homes!(),
        [once(), none(), none()],
        "from app, app switch while held"
    );
    h.state.select_launcher();
    press_release(&mut h.state, &[], EVDEV_HOME);
    assert_eq!(homes!(), [once(), none(), none()], "on launcher");

    home(&mut h.state, KeyState::Pressed);
    h.state.activate_app("two").unwrap();
    home(&mut h.state, KeyState::Released);
    assert_eq!(homes!(), [once(), none(), none()], "app switch while held");

    h.state.show_error("boom");
    home(&mut h.state, KeyState::Pressed);
    h.state.clear_error();
    home(&mut h.state, KeyState::Released);
    assert!(h.state.keyboard_focus_is_launcher());
    assert_eq!(
        homes!(),
        [none(), none(), none()],
        "pressed on error screen"
    );

    home(&mut h.state, KeyState::Pressed);
    h.state.show_error("boom");
    h.state.clear_error();
    home(&mut h.state, KeyState::Released);
    assert!(h.state.keyboard_focus_is_launcher());
    assert_eq!(homes!(), [once(), none(), none()], "error while held");

    h.state.activate_app("one").unwrap();
    let launcher_surface = h.state.mapped_surfaces()[1].clone();
    let keyboard = h.state.seat.keyboard();
    keyboard.set_focus(
        &mut h.state,
        Some(launcher_surface),
        SERIAL_COUNTER.next_serial(),
    );
    assert!(h.state.keyboard_focus_is_launcher());
    press_release(&mut h.state, &[], EVDEV_HOME);
    assert_eq!(homes!(), [once(), none(), none()], "launcher behind app");
    assert_eq!(h.state.mapped_surfaces().len(), 1);

    h.state.activate_app("two").unwrap();
    two.unmap();
    for _ in 0..12 {
        two.dispatch(&mut h);
        launcher.dispatch(&mut h);
    }
    assert!(h.state.keyboard_focus_is_launcher());
    assert_eq!(h.state.mapped_surfaces().len(), 1);
}

#[test]
fn input_device_removal_keeps_the_focus() {
    let mut h = Harness::new("albox-input-removal");
    h.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut h);
    launcher.init_surfaces(&mut h, "launcher");
    h.label_next("one");
    let mut one = SurfaceClient::connect(&mut h);
    one.init_surfaces(&mut h, "one");
    for _ in 0..25 {
        launcher.dispatch(&mut h);
        one.dispatch(&mut h);
    }
    h.state.activate_app("one").unwrap();
    dispatch_evdev_key(&mut h.state, EVDEV_RIGHT, KeyState::Pressed, 100);
    // libinput sends the release of a held key, then the removal.
    dispatch_evdev_key(&mut h.state, EVDEV_RIGHT, KeyState::Released, 101);
    h.state.input_device_removed("keyboard");
    assert!(h.state.keyboard_focus_is_foreground());
    press_release(&mut h.state, &[], EVDEV_DOWN);
    for _ in 0..15 {
        one.dispatch(&mut h);
    }
    let keys: Vec<(u32, u32)> = one
        .observed
        .lock()
        .unwrap()
        .keys
        .iter()
        .map(|(key, pressed, _)| (*key, *pressed))
        .collect();
    let (right, down) = (one.key(EVDEV_RIGHT), one.key(EVDEV_DOWN));
    assert_eq!(keys, [(right, 1), (right, 0), (down, 1), (down, 0)]);
}

#[test]
fn kiosk_unmapped_launcher_no_fallback_keys() {
    let mut h = Harness::new("albox-unmapped-launcher");
    h.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut h);
    launcher.init_surfaces(&mut h, "launcher");
    for _ in 0..20 {
        launcher.dispatch(&mut h);
    }
    launcher.unmap();
    for _ in 0..12 {
        launcher.dispatch(&mut h);
    }
    assert!(!h.state.keyboard_focus_is_foreground());
    assert!(h.state.mapped_surfaces().is_empty());
    assert!(!dispatch_evdev_key(
        &mut h.state,
        EVDEV_ENTER,
        KeyState::Pressed,
        1
    ));
    assert!(!dispatch_evdev_key(&mut h.state, 50, KeyState::Pressed, 2));
    assert!(dispatch_evdev_key(
        &mut h.state,
        EVDEV_HOME,
        KeyState::Pressed,
        3
    ));
    assert!(!h.state.keyboard_focus_is_foreground());
}

#[test]
fn kiosk_recovery_chord_and_error_intercept_app() {
    let (mut h, mut launcher, _flag, _dir) =
        recovery_harness("albox-app-recovery", "ctrl+alt+shift+esc");
    h.label_next("one");
    let mut app = SurfaceClient::connect(&mut h);
    app.init_surfaces(&mut h, "app");
    for _ in 0..20 {
        app.dispatch(&mut h);
        launcher.dispatch(&mut h);
    }
    h.state.activate_app("one").unwrap();
    h.state.show_error("error");
    assert!(!h.state.keyboard_focus_is_foreground());
    assert!(h.state.mapped_surfaces().is_empty());
    assert!(!dispatch_evdev_key(
        &mut h.state,
        EVDEV_ENTER,
        KeyState::Pressed,
        1
    ));
    h.state.clear_error();
    assert!(h.state.keyboard_focus_is_foreground());
    press_release(&mut h.state, &[CTRL, ALT, SHIFT], EVDEV_BACK);
    for _ in 0..10 {
        app.dispatch(&mut h);
    }
    assert!(h.state.stop_requested);
    assert!(app.observed.lock().unwrap().keys.is_empty());
}

const CTRL: u32 = 29;
const ALT: u32 = 56;
const SHIFT: u32 = 42;
const BACKSPACE: u32 = 14;

fn press_release(state: &mut AlboxState, hold: &[u32], key: u32) {
    for m in hold {
        dispatch_evdev_key(state, *m, KeyState::Pressed, 100);
    }
    dispatch_evdev_key(state, key, KeyState::Pressed, 101);
    dispatch_evdev_key(state, key, KeyState::Released, 102);
    for m in hold {
        dispatch_evdev_key(state, *m, KeyState::Released, 103);
    }
}

fn recovery_harness(
    name: &str,
    chord: &str,
) -> (
    Harness,
    SurfaceClient,
    std::path::PathBuf,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("stop");
    let mut harness = Harness::new(name);
    harness.state.recovery = Some(albox_compositor_core::Recovery::new(
        albox_compositor_core::Chord::parse(chord).unwrap(),
        flag.clone(),
    ));
    harness.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut harness);
    launcher.init_surfaces(&mut harness, "recovery launcher");
    assert!(launcher.wait_for(&mut harness, |o| o.configured
        && o.frame_done
        && o.enter > 0));
    (harness, launcher, flag, dir)
}

#[test]
fn recovery_chord_stops_and_is_not_delivered() {
    // The chord key is Escape, which a focused launcher would normally receive.
    let (mut harness, mut launcher, flag, _dir) =
        recovery_harness("albox-recovery-stop", "ctrl+alt+shift+esc");
    press_release(&mut harness.state, &[CTRL, ALT, SHIFT], EVDEV_BACK);
    for _ in 0..30 {
        launcher.dispatch(&mut harness);
    }
    assert!(flag.exists(), "stop flag written");
    assert!(harness.state.stop_requested);
    assert!(
        launcher.observed.lock().unwrap().keys.is_empty(),
        "chord key reached a client"
    );
    println!("RECOVERY_CHORD_STOPS PASS");
}

#[test]
fn recovery_default_chord_and_unwritable_flag_still_stops() {
    let mut harness = Harness::new("albox-recovery-default");
    let chord = albox_compositor_core::Chord::parse(albox_compositor_core::DEFAULT_CHORD).unwrap();
    harness.state.recovery = Some(albox_compositor_core::Recovery::new(
        chord,
        "/nonexistent-dir/stop".into(),
    ));
    press_release(&mut harness.state, &[CTRL, ALT, SHIFT], BACKSPACE);
    assert!(
        harness.state.stop_requested,
        "shutdown proceeds on write failure"
    );
}

#[test]
fn recovery_chord_near_miss_does_nothing() {
    let (mut harness, mut launcher, flag, _dir) =
        recovery_harness("albox-recovery-miss", "ctrl+alt+shift+esc");
    press_release(&mut harness.state, &[CTRL, ALT], EVDEV_BACK); // missing shift
    press_release(&mut harness.state, &[CTRL, SHIFT], EVDEV_BACK); // missing alt
    press_release(&mut harness.state, &[CTRL, ALT, SHIFT], EVDEV_ENTER); // wrong key
    press_release(&mut harness.state, &[], EVDEV_BACK); // key alone
    for _ in 0..30 {
        launcher.dispatch(&mut harness);
    }
    assert!(!flag.exists());
    assert!(!harness.state.stop_requested);
    // The near-miss Escape presses are ordinary keys and still reach the launcher.
    assert!(!launcher.observed.lock().unwrap().keys.is_empty());
    println!("RECOVERY_CHORD_NEAR_MISS PASS");
}

#[test]
fn recovery_chord_parse() {
    use albox_compositor_core::Chord;
    for bad in [
        "",
        "ctrl+alt",
        "ctrl+ctrl+esc",
        "esc+home",
        "ctrl+nokey",
        "key0",
        "key29",
    ] {
        assert!(Chord::parse(bad).is_err(), "{bad}");
    }
    assert!(Chord::parse("key116").is_ok());
    assert!(Chord::parse("Ctrl+Alt+Shift+Backspace").is_ok());
}

/// A target that is always free and always queues; counts its renders.
#[derive(Default)]
struct Renders(usize);

impl RenderTarget for Renders {
    fn flip_pending(&self) -> bool {
        false
    }
    fn render(&mut self, _state: &mut AlboxState) -> Result<RenderOutcome, String> {
        self.0 += 1;
        Ok(RenderOutcome::Queued)
    }
    fn reset_buffers(&mut self) {}
}

/// Renders caused by two back-to-back wakes of the gate.
fn renders_now(state: &mut AlboxState) -> usize {
    let mut target = Renders::default();
    for _ in 0..2 {
        RenderGate::try_render(state, &mut target, true).unwrap();
    }
    target.0
}

#[test]
fn commit_counts_buffer_type_and_marks_dirty() {
    let mut h = Harness::new("albox-commit-count");
    h.state.pacing.force_debug_on();
    h.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut h);
    launcher.init_surfaces(&mut h, "launcher");
    assert!(launcher.wait_for(&mut h, |o| o.configured && o.frame_done));
    assert_eq!(h.state.pacing.buffer_counts(), (0, 1));
    assert!(h.state.gate.is_dirty());
}

#[test]
fn commit_on_a_clean_gate_renders_once() {
    let mut h = Harness::new("albox-commit-renders");
    h.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut h);
    launcher.init_surfaces(&mut h, "launcher");
    assert!(launcher.wait_for(&mut h, |o| o.configured && o.frame_done));
    assert_eq!(renders_now(&mut h.state), 1);
    assert_eq!(renders_now(&mut h.state), 0, "drained");

    // Same surface, size and scene: only the commit can ask for this render.
    launcher.commit_buffer(64, 64);
    for _ in 0..12 {
        launcher.dispatch(&mut h);
    }
    assert_eq!(renders_now(&mut h.state), 1);
}

#[test]
fn error_and_output_size_changes_render_with_nothing_mapped() {
    let mut h = Harness::new("albox-scene-empty");
    assert_eq!(renders_now(&mut h.state), 1);
    assert_eq!(renders_now(&mut h.state), 0, "drained");

    h.state.show_error("boom");
    assert_eq!(renders_now(&mut h.state), 1, "show_error");

    let mode = Mode {
        size: (320, 240).into(),
        refresh: 60_000,
    };
    h.state
        .output
        .change_current_state(Some(mode), None, None, None);
    assert_eq!(renders_now(&mut h.state), 1, "output size");
}

#[test]
fn non_kiosk_client_disconnect_renders() {
    let mut h = Harness::new("albox-scene-dead");
    let mut client = SurfaceClient::connect(&mut h);
    client.init_surfaces(&mut h, "app");
    assert!(client.wait_for(&mut h, |o| o.configured && o.frame_done));
    assert_eq!(renders_now(&mut h.state), 1);
    assert_eq!(renders_now(&mut h.state), 0, "drained");

    drop(client);
    h.pump(20);
    assert!(
        h.state.mapped.is_empty(),
        "the window ended with its client"
    );
    assert_eq!(renders_now(&mut h.state), 1);
}

#[test]
fn scene_change_marks_dirty() {
    let mut h = Harness::new("albox-scene-change");
    h.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut h);
    launcher.init_surfaces(&mut h, "launcher");
    h.label_next("one");
    let mut app = SurfaceClient::connect(&mut h);
    app.init_surfaces(&mut h, "app");
    for _ in 0..20 {
        launcher.dispatch(&mut h);
        app.dispatch(&mut h);
    }
    assert_eq!(renders_now(&mut h.state), 1);
    assert_eq!(renders_now(&mut h.state), 0, "idle");

    h.state.show_error("boom");
    assert_eq!(renders_now(&mut h.state), 1, "show_error");
    h.state.clear_error();
    assert_eq!(renders_now(&mut h.state), 1, "clear_error");
    h.state.activate_app("one").unwrap();
    assert_eq!(renders_now(&mut h.state), 1, "activate_app");
    h.state.select_launcher();
    assert_eq!(renders_now(&mut h.state), 1, "select_launcher");
    h.state.activate_app("one").unwrap();
    assert_eq!(renders_now(&mut h.state), 1);

    dispatch_evdev_key(&mut h.state, EVDEV_HOME, KeyState::Pressed, 100);
    assert_eq!(renders_now(&mut h.state), 1, "Home from app");
    dispatch_evdev_key(&mut h.state, EVDEV_HOME, KeyState::Released, 110);
    assert_eq!(renders_now(&mut h.state), 0, "forwarded release");
    key_sequence(&mut h.state, &[EVDEV_HOME]);
    assert_eq!(renders_now(&mut h.state), 0, "forwarded Home");
    h.state.activate_app("one").unwrap();
    assert_eq!(renders_now(&mut h.state), 1);

    app.unmap();
    for _ in 0..12 {
        app.dispatch(&mut h);
    }
    assert_eq!(renders_now(&mut h.state), 1, "unmap");

    drop(launcher);
    h.pump(20);
    assert!(h.state.mapped_surfaces().is_empty());
    assert_eq!(renders_now(&mut h.state), 1, "client disconnect");
}

/// The launcher with a mapped desync subsurface, the gate drained.
fn launcher_with_subsurface(
    h: &mut Harness,
) -> (
    SurfaceClient,
    wayland_client::protocol::wl_surface::WlSurface,
    WlSubsurface,
) {
    h.trust_next(true);
    let mut launcher = SurfaceClient::connect(h);
    launcher.init_surfaces(h, "launcher");
    let parent = launcher.surface.clone().unwrap();
    let qh = launcher.queue.handle();
    let compositor = launcher.data.compositor.clone().unwrap();
    let child = compositor.create_surface(&qh, ());
    let subsurface = launcher
        .data
        .subcompositor
        .clone()
        .expect("wl_subcompositor")
        .get_subsurface(&child, &parent, &qh, ());
    subsurface.set_desync();
    // Map the child with its own buffer, then apply it on the parent.
    launcher.surface = Some(child.clone());
    launcher.commit_buffer(16, 16);
    launcher.surface = Some(parent);
    launcher.commit_buffer(64, 64);
    for _ in 0..20 {
        launcher.dispatch(h);
    }
    assert_eq!(h.state.mapped.len(), 2, "parent and child mapped");
    assert_eq!(renders_now(&mut h.state), 1);
    (launcher, child, subsurface)
}

#[test]
fn destroyed_subsurface_role_renders_without_a_parent_commit() {
    let mut h = Harness::new("albox-subsurface-role");
    let (mut launcher, _child, subsurface) = launcher_with_subsurface(&mut h);
    subsurface.destroy();
    for _ in 0..12 {
        launcher.dispatch(&mut h);
    }
    assert_eq!(renders_now(&mut h.state), 1);
}

#[test]
fn destroyed_subsurface_surface_renders_without_a_parent_commit() {
    let mut h = Harness::new("albox-subsurface-surface");
    let (mut launcher, child, _subsurface) = launcher_with_subsurface(&mut h);
    child.destroy();
    for _ in 0..12 {
        launcher.dispatch(&mut h);
    }
    assert_eq!(renders_now(&mut h.state), 1);
}

/// A kiosk with a mapped, focused launcher.
fn pending_harness(name: &str) -> (Harness, SurfaceClient) {
    let mut h = Harness::new(name);
    h.trust_next(true);
    let mut launcher = SurfaceClient::connect(&mut h);
    launcher.init_surfaces(&mut h, "launcher");
    assert!(launcher.wait_for(&mut h, |o| o.configured && o.enter > 0));
    (h, launcher)
}

/// A connected app that has no window yet.
fn windowless_app(h: &mut Harness, label: &str) -> SurfaceClient {
    h.label_next(label);
    SurfaceClient::connect(h)
}

fn settle(h: &mut Harness, client: &mut SurfaceClient) {
    for _ in 0..15 {
        client.dispatch(h);
    }
}

fn map(h: &mut Harness, client: &mut SurfaceClient) {
    client.init_surfaces(h, "app");
    settle(h, client);
}

fn remap(h: &mut Harness, client: &mut SurfaceClient) {
    client.unmap();
    settle(h, client);
    client.commit_buffer(64, 64);
    settle(h, client);
}

fn launcher_only(h: &Harness) -> bool {
    h.state.keyboard_focus_is_launcher() && h.state.mapped_surfaces().len() == 1
}

fn app_shown(h: &Harness, label: &str) -> bool {
    h.state.mapped_surfaces().len() == 2
        && h.state.keyboard_focus_is_foreground()
        && h.state
            .selected_app_snapshot()
            .is_some_and(|(_, selected, _)| selected == label)
}

fn activate_aged(h: &mut Harness, label: &str, age: Duration) {
    // Plain subtraction can panic on a machine that booted a moment ago.
    let requested = Instant::now()
        .checked_sub(age)
        .expect("uptime longer than the age");
    assert_eq!(h.state.activate_app_at(label, requested), Ok(()));
}

#[test]
fn pending_activation_shows_the_app_when_its_window_appears() {
    let (mut h, mut launcher) = pending_harness("albox-pending-show");
    let mut app = windowless_app(&mut h, "one");
    assert_eq!(h.state.activate_app("one"), Ok(()));
    assert!(launcher_only(&h), "nothing to show yet");

    key_sequence(&mut h.state, &[EVDEV_RIGHT, EVDEV_DOWN]);
    map(&mut h, &mut app);
    assert!(app_shown(&h, "one"));

    key_sequence(&mut h.state, &[EVDEV_HOME]);
    settle(&mut h, &mut app);
    settle(&mut h, &mut launcher);
    assert!(launcher_only(&h));
    assert_eq!(take_home(&app), (vec![], 0), "Home from the app");
    assert_eq!(take_home(&launcher), (vec![1, 0], 0), "Home from the app");
}

#[test]
fn pending_activation_has_a_time_limit() {
    let (mut h, _launcher) = pending_harness("albox-pending-limit");
    for (label, seconds, shown) in [("early", 25, true), ("late", 31, false)] {
        let age = Duration::from_secs(seconds);
        h.state.select_launcher();
        let mut app = windowless_app(&mut h, label);
        activate_aged(&mut h, label, age);
        map(&mut h, &mut app);
        assert_eq!(app_shown(&h, label), shown, "age {age:?}");
        if !shown {
            remap(&mut h, &mut app);
            assert!(launcher_only(&h), "an expired request stays expired");
            assert_eq!(h.state.activate_app(label), Ok(()));
            assert!(app_shown(&h, label), "a new request shows it");
        }
    }
}

#[test]
fn pending_activation_refused_for_two_windows_leaves_no_request() {
    let (mut h, _launcher) = pending_harness("albox-pending-two");
    let mut app = windowless_app(&mut h, "one");
    assert_eq!(h.state.activate_app("one"), Ok(()));

    let qh = app.queue.handle();
    let extra = app.data.compositor.clone().unwrap().create_surface(&qh, ());
    let extra_xdg = app
        .data
        .wm_base
        .clone()
        .unwrap()
        .get_xdg_surface(&extra, &qh, ());
    let extra_top = extra_xdg.get_toplevel(&qh, ());
    map(&mut h, &mut app);
    assert!(launcher_only(&h), "two windows are refused");

    extra_top.destroy();
    extra_xdg.destroy();
    extra.destroy();
    settle(&mut h, &mut app);
    remap(&mut h, &mut app);
    assert!(launcher_only(&h), "no request left for a later map");

    assert_eq!(h.state.activate_app("one"), Ok(()));
    assert!(app_shown(&h, "one"));
}

#[test]
fn pending_activation_ends_with_a_newer_one_home_or_disconnect() {
    let (mut h, _launcher) = pending_harness("albox-pending-end");
    let mut one = windowless_app(&mut h, "one");
    let mut two = windowless_app(&mut h, "two");
    assert_eq!(h.state.activate_app("one"), Ok(()));
    assert_eq!(h.state.activate_app("two"), Ok(()));
    map(&mut h, &mut one);
    assert!(launcher_only(&h), "replaced request");
    map(&mut h, &mut two);
    assert!(app_shown(&h, "two"));

    h.state.select_launcher();
    let mut three = windowless_app(&mut h, "three");
    assert_eq!(h.state.activate_app("three"), Ok(()));
    key_sequence(&mut h.state, &[EVDEV_HOME]);
    map(&mut h, &mut three);
    assert!(launcher_only(&h), "Home while loading");

    let gone = windowless_app(&mut h, "four");
    assert_eq!(h.state.activate_app("four"), Ok(()));
    drop(gone);
    h.pump(20);
    assert!(!h.state.label_in_use("four"));
    let mut again = windowless_app(&mut h, "four");
    map(&mut h, &mut again);
    assert!(launcher_only(&h), "disconnect ends the request");
}

#[test]
fn pending_activation_ignores_surfaces_that_are_not_windows() {
    let (mut h, _launcher) = pending_harness("albox-pending-roleless");
    for (label, seconds, shown) in [("early", 0, true), ("late", 31, false)] {
        let age = Duration::from_secs(seconds);
        h.state.select_launcher();
        let mut app = windowless_app(&mut h, label);
        activate_aged(&mut h, label, age);

        let qh = app.queue.handle();
        let roleless = app.data.compositor.clone().unwrap().create_surface(&qh, ());
        app.surface = Some(roleless);
        let before = h.state.mapped.len();
        app.commit_buffer(16, 16);
        settle(&mut h, &mut app);
        assert_eq!(h.state.mapped.len(), before + 1, "surface without a role");

        map(&mut h, &mut app);
        assert_eq!(app_shown(&h, label), shown, "age {age:?}");
    }
}

/// Create a toplevel on the client's connection without committing anything.
fn extra_toplevel(
    client: &SurfaceClient,
) -> (
    wayland_client::protocol::wl_surface::WlSurface,
    XdgSurface,
    XdgToplevel,
) {
    let qh = client.queue.handle();
    let compositor = client.data.compositor.clone().unwrap();
    let surface = compositor.create_surface(&qh, ());
    let wm_base = client.data.wm_base.clone().unwrap();
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    (surface, xdg_surface, toplevel)
}

#[test]
fn pending_activation_is_dropped_by_a_newer_one_for_a_running_app() {
    let (mut h, _launcher) = pending_harness("albox-pending-newer");
    let mut running = windowless_app(&mut h, "running");
    map(&mut h, &mut running);

    let mut one = windowless_app(&mut h, "one");
    assert_eq!(h.state.activate_app("one"), Ok(()));
    assert_eq!(h.state.activate_app("running"), Ok(()));
    map(&mut h, &mut one);
    assert!(app_shown(&h, "running"), "the newer app keeps the screen");

    // A newer request that is refused replaces the older one too.
    h.state.select_launcher();
    let mut two = windowless_app(&mut h, "two");
    assert_eq!(h.state.activate_app("two"), Ok(()));
    let _second_window = extra_toplevel(&running);
    settle(&mut h, &mut running);
    assert_eq!(h.state.activate_app("running"), Err("app_unavailable"));
    map(&mut h, &mut two);
    assert!(launcher_only(&h), "a refused newer request");
}

#[test]
fn pending_activation_ends_when_the_launcher_is_cleared() {
    let (mut h, _launcher) = pending_harness("albox-pending-clear");
    let mut app = windowless_app(&mut h, "one");
    assert_eq!(h.state.activate_app("one"), Ok(()));
    h.state.clear_launcher();
    map(&mut h, &mut app);
    assert!(h.state.selected_app_snapshot().is_none());
}

#[test]
fn pending_activation_is_tried_once_for_a_buffer_before_ack_configure() {
    let (mut h, _launcher) = pending_harness("albox-pending-early-buffer");
    let mut app = windowless_app(&mut h, "one");
    assert_eq!(h.state.activate_app("one"), Ok(()));

    // No dispatch before the buffer, so the configure is not acknowledged.
    let (surface, _xdg_surface, _toplevel) = extra_toplevel(&app);
    app.surface = Some(surface);
    let before = h.state.mapped.len();
    app.commit_buffer(64, 64);
    settle(&mut h, &mut app);
    assert_eq!(h.state.mapped.len(), before + 1, "the early buffer maps");

    remap(&mut h, &mut app);
    assert!(launcher_only(&h), "the one attempt is used up");
    assert_eq!(h.state.activate_app("one"), Ok(()));
    assert!(app_shown(&h, "one"));
}

/// Commit without attaching a buffer, optionally with damage or a frame request.
fn commit_without_buffer(client: &SurfaceClient, damage: bool, frame: bool) {
    let surface = client.surface.as_ref().expect("surface");
    if damage {
        surface.damage_buffer(0, 0, 64, 64);
    }
    if frame {
        let _callback = surface.frame(&client.queue.handle(), ());
    }
    surface.commit();
}

fn event_count(h: &Harness, name: &str) -> usize {
    let events = h.state.shared.events();
    events.iter().filter(|event| *event == name).count()
}

#[test]
fn commit_without_a_buffer_keeps_the_app_in_front() {
    let (mut h, _launcher) = pending_harness("albox-no-buffer-app");
    let mut app = windowless_app(&mut h, "one");
    map(&mut h, &mut app);
    assert_eq!(h.state.activate_app("one"), Ok(()));
    settle(&mut h, &mut app);
    let shown = h.state.selected_app_snapshot();

    for (damage, frame) in [(false, false), (true, false), (false, true)] {
        commit_without_buffer(&app, damage, frame);
        settle(&mut h, &mut app);
        assert!(app_shown(&h, "one"), "damage {damage} frame {frame}");
    }
    app.commit_buffer(64, 64);
    settle(&mut h, &mut app);
    assert_eq!(h.state.selected_app_snapshot(), shown, "same activation");

    key_sequence(&mut h.state, &[EVDEV_RIGHT]);
    settle(&mut h, &mut app);
    let observed = app.observed.lock().unwrap();
    assert_eq!(
        (observed.enter, observed.leave),
        (1, 0),
        "focus never moved"
    );
    assert_eq!(observed.keys.len(), 2, "press and release of Right");
}

#[test]
fn commit_without_a_buffer_keeps_the_launcher_and_its_trust() {
    let (mut h, mut launcher) = pending_harness("albox-no-buffer-launcher");
    let sample = h.state.launcher_sample_pixel;
    assert!(sample.is_some());

    for (damage, frame) in [(false, false), (true, false), (false, true)] {
        commit_without_buffer(&launcher, damage, frame);
        settle(&mut h, &mut launcher);
        assert!(launcher_only(&h), "damage {damage} frame {frame}");
        assert_eq!(h.state.launcher_sample_pixel, sample);
        assert_eq!(h.state.sample_pixel, sample);
    }
    launcher.commit_buffer(64, 64);
    settle(&mut h, &mut launcher);
    assert!(launcher_only(&h));
    assert_eq!(event_count(&h, "launcher_buffer_mapped"), 1);
    assert_eq!(event_count(&h, "launcher_buffer_unmapped"), 0);
    let observed = launcher.observed.lock().unwrap();
    assert_eq!(
        (observed.enter, observed.leave),
        (1, 0),
        "focus never moved"
    );
}

#[test]
fn hidden_app_that_commits_without_a_buffer_can_be_activated() {
    let (mut h, _launcher) = pending_harness("albox-no-buffer-hidden");
    let mut app = windowless_app(&mut h, "one");
    map(&mut h, &mut app);
    commit_without_buffer(&app, false, true);
    settle(&mut h, &mut app);
    assert!(launcher_only(&h), "still hidden");

    app.observed.lock().unwrap().frame_done = false;
    assert_eq!(h.state.activate_app("one"), Ok(()));
    assert!(app_shown(&h, "one"), "shown at once, without a new buffer");
    settle(&mut h, &mut app);
    assert!(
        app.observed.lock().unwrap().frame_done,
        "callback of the hidden time"
    );
}

#[test]
fn null_buffer_still_unmaps_after_commits_without_a_buffer() {
    let (mut h, _launcher) = pending_harness("albox-null-buffer");
    let mut app = windowless_app(&mut h, "one");
    map(&mut h, &mut app);
    assert_eq!(h.state.activate_app("one"), Ok(()));
    commit_without_buffer(&app, false, false);
    commit_without_buffer(&app, true, false);
    settle(&mut h, &mut app);
    assert!(app_shown(&h, "one"));

    app.unmap();
    settle(&mut h, &mut app);
    assert!(launcher_only(&h), "null buffer");

    // Unmapped stays unmapped until a buffer comes; the request waits for it.
    assert_eq!(h.state.activate_app("one"), Ok(()));
    commit_without_buffer(&app, false, false);
    settle(&mut h, &mut app);
    assert!(launcher_only(&h), "no buffer yet");
    app.commit_buffer(64, 64);
    settle(&mut h, &mut app);
    assert!(app_shown(&h, "one"));
}

/// A target whose picture never changes, like the board after a commit without damage.
struct NothingNew;

impl RenderTarget for NothingNew {
    fn flip_pending(&self) -> bool {
        false
    }
    fn render(&mut self, _state: &mut AlboxState) -> Result<RenderOutcome, String> {
        Ok(RenderOutcome::Empty)
    }
    fn reset_buffers(&mut self) {}
}

#[test]
fn frame_requests_without_a_buffer_are_answered() {
    let (mut h, _launcher) = pending_harness("albox-frame-only");
    let mut app = windowless_app(&mut h, "one");
    map(&mut h, &mut app);
    assert_eq!(h.state.activate_app("one"), Ok(()));
    settle(&mut h, &mut app);
    RenderGate::try_render(&mut h.state, &mut NothingNew, true).unwrap();
    h.state.gate.callbacks_due = false;

    // The board's steps, without the harness tick that answers everything.
    for round in 0..3 {
        commit_without_buffer(&app, false, true);
        app.conn.flush().unwrap();
        h.display.dispatch_clients(&mut h.state).unwrap();
        let rendered = RenderGate::try_render(&mut h.state, &mut NothingNew, true);
        assert_eq!(rendered, Ok(true), "round {round}");
        assert!(h.state.gate.callbacks_due, "round {round}");
        assert_eq!(h.state.present_frame(round), 1, "round {round}");
        h.state.gate.callbacks_due = false;
    }
}

#[test]
fn destroyed_window_role_unmaps_the_app() {
    let (mut h, _launcher) = pending_harness("albox-role-destroyed");
    let mut app = windowless_app(&mut h, "one");
    let (surface, xdg_surface, toplevel) = extra_toplevel(&app);
    app.surface = Some(surface.clone());
    surface.commit();
    settle(&mut h, &mut app);
    app.commit_buffer(64, 64);
    settle(&mut h, &mut app);
    assert_eq!(h.state.activate_app("one"), Ok(()));
    assert!(app_shown(&h, "one"));

    toplevel.destroy();
    xdg_surface.destroy();
    settle(&mut h, &mut app);
    assert!(launcher_only(&h), "role destroyed");
    commit_without_buffer(&app, false, false);
    settle(&mut h, &mut app);
    assert!(launcher_only(&h), "commit without a role");

    // The same surface becomes a window again: its old picture must not count.
    let qh = app.queue.handle();
    let wm_base = app.data.wm_base.clone().unwrap();
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let _toplevel = xdg_surface.get_toplevel(&qh, ());
    surface.commit();
    settle(&mut h, &mut app);
    assert_eq!(h.state.activate_app("one"), Ok(()));
    assert!(launcher_only(&h), "no new buffer yet");
    app.commit_buffer(64, 64);
    settle(&mut h, &mut app);
    assert!(app_shown(&h, "one"));
}

#[test]
fn closed_subsurfaces_do_not_stay_in_the_list() {
    let (mut h, _launcher) = pending_harness("albox-closed-children");
    let mut app = windowless_app(&mut h, "one");
    map(&mut h, &mut app);
    assert_eq!(h.state.activate_app("one"), Ok(()));
    let parent = app.surface.clone().unwrap();
    let qh = app.queue.handle();
    for round in 0..30 {
        let child = app.data.compositor.clone().unwrap().create_surface(&qh, ());
        let subsurface = app
            .data
            .subcompositor
            .clone()
            .expect("wl_subcompositor")
            .get_subsurface(&child, &parent, &qh, ());
        app.surface = Some(child.clone());
        app.commit_buffer(16, 16);
        app.surface = Some(parent.clone());
        app.commit_buffer(64, 64);
        settle(&mut h, &mut app);
        assert_eq!(h.state.mapped.len(), 3, "round {round}: child mapped");

        subsurface.destroy();
        child.destroy();
        app.commit_buffer(64, 64);
        settle(&mut h, &mut app);
        assert_eq!(h.state.mapped.len(), 2, "round {round}: child gone");
        assert!(app_shown(&h, "one"), "round {round}");
    }
    drop(app);
    h.pump(20);
    assert_eq!(h.state.mapped.len(), 1, "after the disconnect");
    assert!(launcher_only(&h));
}

#[test]
fn destroyed_surface_of_an_app_in_front_gives_the_launcher_the_focus_once() {
    let (mut h, mut launcher) = pending_harness("albox-surface-destroyed");
    let mut app = windowless_app(&mut h, "one");
    let (surface, xdg_surface, toplevel) = extra_toplevel(&app);
    app.surface = Some(surface.clone());
    surface.commit();
    settle(&mut h, &mut app);
    app.commit_buffer(64, 64);
    settle(&mut h, &mut app);
    assert_eq!(h.state.activate_app("one"), Ok(()));
    settle(&mut h, &mut launcher);
    let focus_events = event_count(&h, "launcher_focus");
    let enters = launcher.observed.lock().unwrap().enter;

    // The surface goes first, the role after it: one switch, not two.
    surface.destroy();
    settle(&mut h, &mut app);
    assert!(launcher_only(&h), "surface destroyed");
    toplevel.destroy();
    xdg_surface.destroy();
    settle(&mut h, &mut app);
    settle(&mut h, &mut launcher);
    assert!(launcher_only(&h), "role destroyed after it");
    assert_eq!(event_count(&h, "launcher_focus"), focus_events + 1);
    assert_eq!(launcher.observed.lock().unwrap().enter, enters + 1);
}

#[test]
fn closed_launcher_child_surface_leaves_trust_focus_and_screen() {
    let mut h = Harness::new("albox-launcher-child-closed");
    let (mut launcher, child, subsurface) = launcher_with_subsurface(&mut h);
    let sample = h.state.launcher_sample_pixel;
    let trusted = h.state.shell.trusted_identity();
    let (enters, leaves) = {
        let observed = launcher.observed.lock().unwrap();
        (observed.enter, observed.leave)
    };
    assert!(trusted.is_some() && sample.is_some());
    assert!(h.state.keyboard_focus_is_launcher());

    subsurface.destroy();
    child.destroy();
    settle(&mut h, &mut launcher);
    assert_eq!(h.state.mapped.len(), 1, "child left the list");
    assert_eq!(renders_now(&mut h.state), 1, "one repaint");
    assert_eq!(renders_now(&mut h.state), 0, "and no more");
    assert_eq!(h.state.shell.trusted_identity(), trusted);
    assert_eq!(h.state.launcher_sample_pixel, sample);
    assert!(h.state.keyboard_focus_is_launcher());
    let observed = launcher.observed.lock().unwrap();
    assert_eq!(
        (observed.enter, observed.leave),
        (enters, leaves),
        "focus never moved"
    );
}

#[test]
fn pending_activation_shows_a_window_whose_surface_had_a_buffer_before_its_role() {
    let (mut h, _launcher) = pending_harness("albox-pending-buffer-before-role");
    let mut app = windowless_app(&mut h, "one");
    assert_eq!(h.state.activate_app("one"), Ok(()));

    let qh = app.queue.handle();
    let surface = app.data.compositor.clone().unwrap().create_surface(&qh, ());
    app.surface = Some(surface.clone());
    app.commit_buffer(16, 16);
    settle(&mut h, &mut app);
    assert!(launcher_only(&h), "a surface without a role is no window");

    let xdg_surface = app
        .data
        .wm_base
        .clone()
        .unwrap()
        .get_xdg_surface(&surface, &qh, ());
    let _toplevel = xdg_surface.get_toplevel(&qh, ());
    surface.commit();
    settle(&mut h, &mut app);
    app.commit_buffer(64, 64);
    settle(&mut h, &mut app);
    assert!(app_shown(&h, "one"));
}
