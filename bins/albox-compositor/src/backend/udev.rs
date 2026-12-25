use std::cell::RefCell;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use albox_compositor_core::{AlboxState, RenderGate, SharedState};
use smithay::backend::drm::{DrmDeviceNotifier, DrmEvent};
use smithay::backend::input::{InputEvent, KeyboardKeyEvent};
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::session::libseat::{LibSeatSession, LibSeatSessionNotifier};
use smithay::backend::session::{Event as SessionEvent, Session};
use smithay::backend::udev::{self as smithay_udev, UdevBackend};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{
    EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken,
};
use smithay::reexports::input as libinput;
use smithay::reexports::rustix::fs::OFlags;
use smithay::reexports::wayland_server::Display;

use super::drm::{BoardTarget, DrmBoard};
use crate::control::Control;
use crate::launcher::{arm_recovery, Config, Supervisor, SOCKET_NAME, TERMINATE};

pub struct SessionLifetime {
    pub session: LibSeatSession,
    pub notifier: LibSeatSessionNotifier,
    pub seat_name: String,
}

impl SessionLifetime {
    pub fn open() -> Result<Self, String> {
        let (session, notifier) =
            LibSeatSession::new().map_err(|e| format!("libseat session: {e}"))?;
        let seat_name = session.seat();
        Ok(Self {
            session,
            notifier,
            seat_name,
        })
    }

    pub fn card(&self) -> Result<PathBuf, String> {
        if let Some(path) = smithay_udev::primary_gpu(&self.seat_name)
            .map_err(|e| format!("udev primary GPU: {e}"))?
        {
            return Ok(path);
        }
        let card = PathBuf::from("/dev/dri/card0");
        if card.exists() {
            Ok(card)
        } else {
            Err("no DRM card found under /dev/dri".into())
        }
    }

    pub fn open_card(&mut self, path: &std::path::Path) -> Result<std::os::fd::OwnedFd, String> {
        self.session
            .open(path, OFlags::RDWR | OFlags::CLOEXEC)
            .map_err(|e| format!("open {}: {e}", path.display()))
    }
}

pub fn run(shared: SharedState, config: Config) -> Result<(), String> {
    let mut sessions = SessionLifetime::open()?;
    let seat_name = sessions.seat_name.clone();
    let card = sessions.card()?;
    let drm_fd = sessions.open_card(&card)?;

    let display: Display<AlboxState> = Display::new().map_err(|e| format!("display: {e}"))?;
    // Managed mode has no public socket: every client is minted over the control socket.
    let listener = match config.control {
        Some(_) => None,
        None => Some(
            smithay::wayland::socket::ListeningSocketSource::with_name(SOCKET_NAME)
                .map_err(|e| format!("wayland socket: {e}"))?,
        ),
    };
    let control = config
        .control
        .as_ref()
        .map(|c| Control::bind(c).map_err(|e| format!("control socket: {e}")))
        .transpose()?;
    if let Some(control) = &control {
        println!("MANAGED_MODE public_socket=off epoch={}", control.epoch());
    }

    let mut event_loop: EventLoop<'static, BoardState> =
        EventLoop::try_new().map_err(|e| format!("event loop: {e}"))?;
    let handle = event_loop.handle();
    let mut state = BoardState {
        albox: AlboxState::new(&display.handle(), shared),
        display,
        drm: None,
        drm_notifier: None,
        libinput: None,
        active: sessions.session.is_active(),
        start: Instant::now(),
        card: card.clone(),
        remote_keys: 0,
        remote_keys_reported: false,
        input_devices: 0,
        handle: handle.clone(),
        drm_generation: 1,
        flip_id: 0,
        control,
        launcher: Supervisor::new(
            config.apps,
            std::path::Path::new(&std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default()),
        ),
    };
    arm_recovery(&mut state.albox, config.recovery);
    let (drm, notifier) =
        DrmBoard::new(&card, drm_fd, &mut state.albox, &state.display.handle(), 0)?;
    state
        .albox
        .configure_output(drm.mode_size(), drm.mode_refresh());
    state.flip_id = drm.next_flip_id();
    state.drm = Some(drm);
    state.drm_notifier = Some(
        register_drm_notifier(&handle, notifier, state.drm_generation)
            .map_err(|e| format!("initial drm notifier: {e}"))?,
    );

    state
        .launcher
        .tick(&mut state.display.handle(), &mut state.albox);

    let session = RefCell::new(sessions.session.clone());
    let card_for_resume = card.clone();
    event_loop
        .handle()
        .insert_source(sessions.notifier, move |event, _, state| match event {
            SessionEvent::PauseSession => state.on_session_pause(),
            SessionEvent::ActivateSession => {
                let mut session = session.borrow_mut();
                if let Err(error) = state.on_session_activate(&mut session, &card_for_resume) {
                    eprintln!("BOARD_DRM_REACQUIRE_ERROR {error}");
                }
                state.resume_input();
            }
        })
        .map_err(|e| format!("session notifier source: {e}"))?;

    let mut libinput_context =
        libinput::Libinput::new_with_udev(LibinputSessionInterface::from(sessions.session.clone()));
    libinput_context
        .udev_assign_seat(&seat_name)
        .map_err(|_| "libinput udev seat assignment failed".to_string())?;
    state.libinput = Some(libinput_context.clone());
    state.drain_input();
    let input_backend = LibinputInputBackend::new(libinput_context);
    event_loop
        .handle()
        .insert_source(input_backend, |event, _, state| match event {
            InputEvent::Keyboard { event } => {
                on_key(state, &event);
                // The key may have changed the scene (HOME): send and draw now.
                state.flush_clients();
                state.try_render();
            }
            InputEvent::DeviceAdded { device } => on_device_added(state, device),
            InputEvent::DeviceRemoved { device } => on_device_removed(state, device),
            _ => {}
        })
        .map_err(|e| format!("libinput source: {e}"))?;

    let udev = UdevBackend::new(&seat_name).map_err(|e| format!("udev backend: {e}"))?;
    event_loop
        .handle()
        .insert_source(udev, |event, _, state| match event {
            smithay_udev::UdevEvent::Changed { .. } => {
                if let Some(drm) = state.drm.as_mut() {
                    match drm.reprobe() {
                        Ok(()) => state.albox.gate.mark_dirty(),
                        Err(error) => eprintln!("BOARD_DRM_HOTPLUG_ERROR {error}"),
                    }
                }
            }
            smithay_udev::UdevEvent::Removed { .. } => {
                state.albox.clear_keyboard_focus();
                state.albox.shared.record("drm_removed");
            }
            smithay_udev::UdevEvent::Added { path, .. } => {
                state
                    .albox
                    .shared
                    .record(format!("drm_added:{}", path.display()));
            }
        })
        .map_err(|e| format!("udev source: {e}"))?;

    if let Some(listener) = listener {
        event_loop
            .handle()
            .insert_source(listener, |stream, _, state| {
                // Public-socket clients are never trusted; only the supervised launcher is.
                let _ = state
                    .display
                    .handle()
                    .insert_client(stream, Arc::new(state.albox.client_state()));
            })
            .map_err(|e| format!("wayland source: {e}"))?;
    }

    // Serve clients as soon as they write, so a commit does not wait for a tick.
    let display_fd = state
        .display
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| format!("display fd: {e}"))?;
    event_loop
        .handle()
        .insert_source(
            Generic::new(display_fd, Interest::READ, Mode::Level),
            |_, _, state| {
                let served = state.service_clients();
                state.try_render();
                match served {
                    Err(error) if error.kind() != std::io::ErrorKind::Interrupted => {
                        eprintln!("BOARD_WAYLAND_DISPATCH_ERROR {error}");
                        // The tick keeps dispatching.
                        Ok(PostAction::Remove)
                    }
                    _ => Ok(PostAction::Continue),
                }
            },
        )
        .map_err(|e| format!("display source: {e}"))?;

    event_loop
        .handle()
        .insert_source(
            smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(16)),
            |_, _, state| {
                if let Some(control) = state.control.as_mut() {
                    control.pump(&mut state.display.handle(), &mut state.albox);
                }
                let _ = state.service_clients();
                state
                    .launcher
                    .tick(&mut state.display.handle(), &mut state.albox);
                state.albox.gate.on_tick();
                state.try_render();
                // Idle ticks reach this too: the flag refresh is cheap and clone-free.
                let events_len = if state.albox.pacing.debug_on() {
                    state.albox.shared.events_len()
                } else {
                    0
                };
                state
                    .albox
                    .pacing
                    .tick(std::time::Instant::now(), events_len);
                state.send_due_callbacks();
                if state.remote_keys >= 6 && !state.remote_keys_reported {
                    state.remote_keys_reported = true;
                    println!("BOARD_REMOTE_KEYS_OBSERVED count={}", state.remote_keys);
                }
                smithay::reexports::calloop::timer::TimeoutAction::ToDuration(
                    Duration::from_millis(16),
                )
            },
        )
        .map_err(|e| format!("timer source: {e}"))?;

    // Bounded turns so a signal is noticed even when no source is ready. A signal that
    // interrupts a dispatch (EINTR) is a clean stop; dropping `state` reaps the apps and
    // tears DRM down.
    while !TERMINATE.load(Ordering::SeqCst) {
        if let Err(error) = event_loop.dispatch(Some(Duration::from_millis(100)), &mut state) {
            if TERMINATE.load(Ordering::SeqCst) {
                break;
            }
            return Err(format!("event loop run: {error}"));
        }
    }
    println!("BOARD_SHUTDOWN signal");
    Ok(())
}

/// Route one key. The caller flushes the clients and renders.
fn on_key(state: &mut BoardState, event: &impl KeyboardKeyEvent<LibinputInputBackend>) {
    let xkb: u32 = event.key_code().into();
    let key_state = event.state();
    let Some(code) = albox_compositor_core::input::xkb_to_evdev(xkb) else {
        println!("BOARD_INPUT_KEY_IGNORED xkb={xkb} reason=below-offset");
        return;
    };
    if !state.active || state.input_devices == 0 {
        println!(
            "BOARD_INPUT_KEY_IGNORED xkb={xkb} evdev={code} reason=inactive active={} devices={}",
            state.active, state.input_devices
        );
        return;
    }
    if state.albox.pacing.debug_on() {
        state.albox.pacing.on_key(std::time::Instant::now());
    }
    let time = state.start.elapsed().as_millis() as u32;
    let focused = state.albox.keyboard_focus_is_launcher();
    let routed = crate::launcher::dispatch_key(&mut state.albox, code, key_state, time);
    println!(
        "BOARD_INPUT_KEY xkb={xkb} evdev={code} state={key_state:?} active={} focused={focused} routed={routed}",
        state.active
    );
    if routed && matches!(code, 103 | 28 | 1) {
        println!("BOARD_REMOTE_KEY code={code} state={key_state:?} focused={focused}");
        state.albox.shared.record(format!("remote_key:{code}"));
        state.remote_keys += 1;
    }
}

fn on_device_added(state: &mut BoardState, device: libinput::Device) {
    use libinput::DeviceCapability;
    let keyboard = device.has_capability(DeviceCapability::Keyboard);
    println!(
        "BOARD_INPUT_DEVICE_ADDED name={:?} sysname={} keyboard={keyboard}",
        device.name(),
        device.sysname()
    );
    if keyboard {
        state.input_devices += 1;
    }
    state
        .albox
        .shared
        .record(format!("input_added:{}", device.name()));
}

fn on_device_removed(state: &mut BoardState, device: libinput::Device) {
    use libinput::DeviceCapability;
    println!("BOARD_INPUT_DEVICE_REMOVED name={:?}", device.name());
    if device.has_capability(DeviceCapability::Keyboard) {
        state.input_devices = state.input_devices.saturating_sub(1);
    }
    state.albox.input_device_removed(device.name());
}

fn register_drm_notifier(
    handle: &LoopHandle<'static, BoardState>,
    notifier: DrmDeviceNotifier,
    generation: u64,
) -> Result<RegistrationToken, String> {
    let token = handle
        .insert_source(notifier, |event, _, state| {
            if !state.active {
                return;
            }
            match event {
                DrmEvent::VBlank(event_crtc) => {
                    if let Some(drm) = state.drm.as_mut() {
                        if !drm.vblank(event_crtc) {
                            return;
                        }
                        if let Err(error) = drm.complete_flip(&mut state.albox) {
                            eprintln!("BOARD_DRM_FLIP_ERROR {error}");
                            let dh = state.display.handle();
                            state.albox.gate.frame_lost(&mut BoardTarget { drm, dh });
                        }
                        // The flip released the buffer the display showed before.
                        state.flush_clients();
                    }
                    state.try_render();
                }
                DrmEvent::Error(error) => eprintln!("BOARD_DRM_EVENT_ERROR {error}"),
            }
        })
        .map_err(|e| format!("drm notifier source: {e}"))?;
    println!("BOARD_DRM_VBLANK_NOTIFIER registered generation={generation}");
    Ok(token)
}

struct BoardState {
    albox: AlboxState,
    display: Display<AlboxState>,
    drm: Option<DrmBoard>,
    /// The event source of `drm`; it must go when the board goes.
    drm_notifier: Option<RegistrationToken>,
    /// The same context as in the input source, to suspend and resume it.
    libinput: Option<libinput::Libinput>,
    active: bool,
    start: Instant,
    card: PathBuf,
    /// `remote_key:` events recorded so far.
    remote_keys: usize,
    remote_keys_reported: bool,
    input_devices: usize,
    handle: LoopHandle<'static, BoardState>,
    drm_generation: u64,
    flip_id: u64,
    control: Option<Control>,
    launcher: Supervisor,
}

impl Drop for BoardState {
    /// Every exit path after the apps or DRM exist: reap the apps, then release DRM once.
    fn drop(&mut self) {
        self.launcher.reap_all();
        if let Some(drm) = self.drm.take() {
            drm.teardown();
        }
    }
}

impl BoardState {
    fn flush_clients(&mut self) {
        let _ = self.display.flush_clients();
        if self.albox.pacing.debug_on() {
            self.albox.pacing.on_flush(std::time::Instant::now());
        }
    }

    /// Read client requests and answer them; runs whether or not the seat is active.
    fn service_clients(&mut self) -> std::io::Result<usize> {
        let dispatched = self.display.dispatch_clients(&mut self.albox);
        self.albox.drain_disconnects();
        self.flush_clients();
        dispatched
    }

    fn try_render(&mut self) {
        let Some(drm) = self.drm.as_mut() else {
            return;
        };
        let dh = self.display.handle();
        let mut target = BoardTarget { drm, dh };
        if let Err(error) = RenderGate::try_render(&mut self.albox, &mut target, self.active) {
            eprintln!("BOARD_DRM_RENDER_ERROR {error}");
        }
    }

    /// Answer a commit that changed no pixels, at most once per tick.
    fn send_due_callbacks(&mut self) {
        let Some(drm) = self.drm.as_ref() else {
            return;
        };
        if !self.active || !self.albox.gate.callbacks_due || drm.flip_pending() {
            return;
        }
        let time = drm.elapsed_millis();
        if self.albox.present_frame(time) > 0 {
            self.flush_clients();
            if self.albox.pacing.debug_on() {
                self.albox
                    .pacing
                    .on_callbacks_flushed(std::time::Instant::now());
            }
        }
        self.albox.gate.callbacks_due = false;
    }

    /// Handle events that libinput queued without waking its fd: it does so when
    /// it opens or closes devices.
    fn drain_input(&mut self) {
        use libinput::event::device::DeviceEvent;
        use libinput::event::keyboard::KeyboardEvent;
        use libinput::event::EventTrait;
        let Some(mut context) = self.libinput.clone() else {
            return;
        };
        for event in &mut context {
            match event {
                libinput::Event::Device(DeviceEvent::Added(event)) => {
                    on_device_added(self, event.device());
                }
                libinput::Event::Device(DeviceEvent::Removed(event)) => {
                    on_device_removed(self, event.device());
                }
                libinput::Event::Keyboard(KeyboardEvent::Key(event)) => on_key(self, &event),
                _ => {}
            }
        }
    }

    /// The session took the devices away. libinput does not open them again by
    /// itself, so close them properly. It releases the keys that are still held.
    fn suspend_input(&mut self) {
        if let Some(context) = self.libinput.as_mut() {
            context.suspend();
        }
        self.drain_input();
    }

    fn resume_input(&mut self) {
        let Some(context) = self.libinput.as_mut() else {
            return;
        };
        if context.resume().is_err() {
            eprintln!("BOARD_INPUT_RESUME_ERROR");
        }
        self.drain_input();
    }

    fn on_session_pause(&mut self) {
        // While still active, so that key releases are routed.
        self.suspend_input();
        self.active = false;
        self.albox.clear_keyboard_focus();
        self.albox.shared.record("seat_pause");
        println!("BOARD_SEAT_PAUSE card={}", self.card.display());
        println!(
            "BOARD_DRM_VBLANK_NOTIFIER disabled generation={}",
            self.drm_generation
        );
        // A paused device reports an error for every wake-up of its old source.
        if let Some(token) = self.drm_notifier.take() {
            self.handle.remove(token);
        }
        if let Some(drm) = self.drm.take() {
            self.flip_id = drm.next_flip_id();
            drm.teardown();
        }
    }

    fn on_session_activate(
        &mut self,
        session: &mut LibSeatSession,
        card: &std::path::Path,
    ) -> Result<(), String> {
        if TERMINATE.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.albox.shared.record("seat_activate");
        println!("BOARD_SEAT_ACTIVATE card={}", self.card.display());
        let fd = session
            .open(card, OFlags::RDWR | OFlags::CLOEXEC)
            .map_err(|e| format!("reopen {}: {e}", card.display()))?;
        let mut dh = self.display.handle();
        let (mut drm, notifier) = DrmBoard::new(card, fd, &mut self.albox, &dh, self.flip_id)?;
        self.albox
            .configure_output(drm.mode_size(), drm.mode_refresh());
        println!(
            "BOARD_SEAT_REACQUIRE connector={} gpu={} dev_t={} next_flip={}",
            drm.connector_name(),
            drm.gpu_device().display(),
            drm.gpu_dev_t(),
            drm.next_flip_id()
        );
        self.flip_id = drm.next_flip_id();
        if let Err(error) = drm.force_repaint(&mut self.albox, &mut dh) {
            eprintln!("BOARD_DRM_RESTORE_REPAINT_ERROR {error}");
            let target = &mut BoardTarget { drm: &mut drm, dh };
            self.albox.gate.frame_lost(target);
        }
        self.drm = Some(drm);
        self.albox.gate.mark_dirty();
        self.drm_generation += 1;
        let generation = self.drm_generation;
        self.drm_notifier = Some(register_drm_notifier(&self.handle, notifier, generation)?);
        self.active = true;
        self.albox.sync_launcher_focus();
        Ok(())
    }
}
