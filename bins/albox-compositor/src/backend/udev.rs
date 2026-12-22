use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use albox_compositor_core::{AlboxState, SharedState};
use smithay::backend::drm::{DrmDeviceNotifier, DrmEvent};
use smithay::backend::input::{InputEvent, KeyboardKeyEvent};
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::session::libseat::{LibSeatSession, LibSeatSessionNotifier};
use smithay::backend::session::{Event as SessionEvent, Session};
use smithay::backend::udev::{self as smithay_udev, UdevBackend};
use smithay::reexports::calloop::{EventLoop, LoopHandle};
use smithay::reexports::input as libinput;
use smithay::reexports::rustix::fs::OFlags;
use smithay::reexports::wayland_server::Display;

use super::drm::DrmBoard;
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
        active: sessions.session.is_active(),
        start: Instant::now(),
        card: card.clone(),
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
    register_drm_notifier(&handle, notifier, state.drm_generation)
        .map_err(|e| format!("initial drm notifier: {e}"))?;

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
            }
        })
        .map_err(|e| format!("session notifier source: {e}"))?;

    let mut libinput_context =
        libinput::Libinput::new_with_udev(LibinputSessionInterface::from(sessions.session.clone()));
    libinput_context
        .udev_assign_seat(&seat_name)
        .map_err(|_| "libinput udev seat assignment failed".to_string())?;
    use libinput::event::EventTrait;
    // Seat assignment queues device events without waking the libinput fd.
    // Drain only the queue; calloop will dispatch new input as usual.
    for event in &mut libinput_context {
        match event {
            libinput::Event::Device(libinput::event::DeviceEvent::Added(event)) => {
                on_device_added(&mut state, event.device());
            }
            libinput::Event::Device(libinput::event::DeviceEvent::Removed(event)) => {
                on_device_removed(&mut state, event.device());
            }
            _ => {}
        }
    }
    let input_backend = LibinputInputBackend::new(libinput_context);
    event_loop
        .handle()
        .insert_source(input_backend, |event, _, state| match event {
            InputEvent::Keyboard { event } => {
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
                    println!(
                        "BOARD_REMOTE_KEY code={code} state={key_state:?} focused={focused}"
                    );
                    state.albox.shared.record(format!("remote_key:{code}"));
                }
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
                    if let Err(error) = drm.reprobe() {
                        eprintln!("BOARD_DRM_HOTPLUG_ERROR {error}");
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

    event_loop
        .handle()
        .insert_source(
            smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(16)),
            |_, _, state| {
                if let Some(control) = state.control.as_mut() {
                    control.pump(&mut state.display.handle(), &mut state.albox);
                }
                let _ = state.display.dispatch_clients(&mut state.albox);
                let _ = state.display.flush_clients();
                if state.albox.pacing.debug_on() {
                    state.albox.pacing.on_flush(std::time::Instant::now());
                }
                state.albox.drain_disconnects();
                state
                    .launcher
                    .tick(&mut state.display.handle(), &mut state.albox);
                if state.active {
                    if let Some(drm) = state.drm.as_mut() {
                        if let Err(error) = drm.render_and_queue(&mut state.albox) {
                            eprintln!("BOARD_DRM_RENDER_ERROR {error}");
                        }
                    }
                }
                let keys = state
                    .albox
                    .shared
                    .events()
                    .iter()
                    .filter(|event| event.starts_with("remote_key:"))
                    .count();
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
                if keys >= 6 && !state.remote_keys_reported {
                    state.remote_keys_reported = true;
                    println!("BOARD_REMOTE_KEYS_OBSERVED count={keys}");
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
    state.albox.clear_keyboard_focus();
    state
        .albox
        .shared
        .record(format!("input_removed:{}", device.name()));
}

fn register_drm_notifier(
    handle: &LoopHandle<'static, BoardState>,
    notifier: DrmDeviceNotifier,
    generation: u64,
) -> Result<(), String> {
    handle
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
                        }
                    }
                }
                DrmEvent::Error(error) => eprintln!("BOARD_DRM_EVENT_ERROR {error}"),
            }
        })
        .map_err(|e| format!("drm notifier source: {e}"))?;
    println!("BOARD_DRM_VBLANK_NOTIFIER registered generation={generation}");
    Ok(())
}

struct BoardState {
    albox: AlboxState,
    display: Display<AlboxState>,
    drm: Option<DrmBoard>,
    active: bool,
    start: Instant,
    card: PathBuf,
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
    fn on_session_pause(&mut self) {
        self.active = false;
        self.albox.clear_keyboard_focus();
        self.albox.shared.record("seat_pause");
        println!("BOARD_SEAT_PAUSE card={}", self.card.display());
        println!(
            "BOARD_DRM_VBLANK_NOTIFIER disabled generation={}",
            self.drm_generation
        );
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
        let dh = self.display.handle();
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
        if let Err(error) = drm.force_repaint(&mut self.albox) {
            eprintln!("BOARD_DRM_RESTORE_REPAINT_ERROR {error}");
        }
        self.drm = Some(drm);
        self.drm_generation += 1;
        let generation = self.drm_generation;
        register_drm_notifier(&self.handle, notifier, generation)?;
        self.active = true;
        self.albox.sync_launcher_focus();
        Ok(())
    }
}
