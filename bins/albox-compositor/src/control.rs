//! Managed-mode control over the IPC broker bus (see docs/control.md).
//!
//! No direct `control.sock` is created. A dedicated worker thread owns a
//! [`ReconnectingBus`] registered as `com.albox.system.compositor` and forwards
//! incoming requests to the compositor event loop over a [`calloop::channel`].
//! Broker restarts and dispatcher disconnects close zero Wayland clients and
//! never free the launcher slot.

use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use albox_compositor_core::AlboxState;
use albox_ipc::broker::{read_broker_uid, BROKER_UID_FILE, DISPATCHER_ID};
use albox_ipc::{
    ConnectState, Error as IpcError, Kind as FrameKind, Message, ReconnectPolicy, ReconnectingBus,
};
use serde_json::{json, Value};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::DisplayHandle;

pub const COMPOSITOR_ID: &str = "com.albox.system.compositor";
pub const DEFAULT_BUS: &str = "/run/albox/ipc-broker.sock";
const MAX_LABEL: usize = 64;
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
const SLICE: Duration = Duration::from_millis(25);
const RECV_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlConfig {
    pub bus: PathBuf,
    /// Optional override for tests; `None` reads `BROKER_UID_FILE` owned by uid 0.
    pub broker_uid: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Launcher,
    App,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Launcher => "launcher",
            Kind::App => "app",
        }
    }
}

pub struct BusRequest {
    message: Message,
    reply: mpsc::SyncSender<BusReply>,
}

enum BusReply {
    Ok(Value),
    Fd { payload: Value, fd: OwnedFd },
    Error { code: &'static str, message: String },
}

pub struct Control {
    epoch: u64,
    created: Vec<(ClientId, String, Kind)>,
    launcher: Option<ClientId>,
    rx: Option<calloop::channel::Channel<BusRequest>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Control {
    pub fn start(config: &ControlConfig) -> std::io::Result<Self> {
        let broker_uid = match config.broker_uid {
            Some(uid) => uid,
            None => read_broker_uid(BROKER_UID_FILE, 0)?,
        };
        // One epoch per compositor start; broker reconnects within it see the same value.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let epoch = nanos ^ (u64::from(std::process::id()) << 48) | 1;
        let (tx, rx) = calloop::channel::channel::<BusRequest>();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let bus_path = config.bus.clone();
        let worker = thread::Builder::new()
            .name("albox-control-bus".into())
            .spawn(move || bus_loop(bus_path, broker_uid, tx, worker_stop))?;
        Ok(Self {
            epoch,
            created: Vec::new(),
            launcher: None,
            rx: Some(rx),
            stop,
            worker: Some(worker),
        })
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Moves the request channel out so a calloop backend can register it directly.
    #[cfg_attr(feature = "host", allow(dead_code))]
    pub fn take_channel(&mut self) -> Option<calloop::channel::Channel<BusRequest>> {
        self.rx.take()
    }

    /// Handles one request delivered by the bus worker thread.
    pub fn handle_request_msg(
        &mut self,
        req: BusRequest,
        dh: &mut DisplayHandle,
        state: &mut AlboxState,
    ) {
        let reply = self.handle_request(&req.message, dh, state);
        // If the worker timed out or exited, OwnedFd drops here and Wayland sees EOF.
        let _ = req.reply.send(reply);
    }

    /// Prunes disconnected clients and drains any queued requests (when `rx` is still owned).
    pub fn pump(&mut self, dh: &mut DisplayHandle, state: &mut AlboxState) {
        self.prune_disconnected(state);
        while let Some(req) = self.rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.handle_request_msg(req, dh, state);
        }
    }

    /// Forget created clients after Wayland has processed their disconnects.
    fn prune_disconnected(&mut self, state: &mut AlboxState) {
        state.drain_disconnects();
        for (id, _, _) in &self.created {
            if state.client_label(id).is_none() {
                println!("CONTROL_CLIENT_DISCONNECTED id={id:?}");
            }
        }
        self.created
            .retain(|(id, _, _)| state.client_label(id).is_some());
        if self
            .launcher
            .as_ref()
            .is_some_and(|id| state.client_label(id).is_none())
        {
            self.launcher = None;
        }
    }

    fn handle_request(
        &mut self,
        msg: &Message,
        dh: &mut DisplayHandle,
        state: &mut AlboxState,
    ) -> BusReply {
        self.prune_disconnected(state);
        if msg.from.as_deref() != Some(DISPATCHER_ID) {
            return BusReply::Error {
                code: "permission_denied",
                message: "caller must be dispatcher".into(),
            };
        }
        match msg.op.as_str() {
            "list_clients" => {
                let clients: Vec<Value> = self
                    .created
                    .iter()
                    .map(|(_, label, kind)| {
                        json!({
                            "label": label,
                            "kind": kind.as_str(),
                        })
                    })
                    .collect();
                BusReply::Ok(json!({
                    "epoch": self.epoch,
                    "clients": clients,
                }))
            }
            "create_client" => match parse_create_client(&msg.payload) {
                Err(why) => BusReply::Error {
                    code: "bad_request",
                    message: why.into(),
                },
                Ok((_, Kind::Launcher)) if self.launcher.is_some() => BusReply::Error {
                    code: "launcher_exists",
                    message: "a launcher already exists".into(),
                },
                Ok((label, _)) if state.label_in_use(&label) => BusReply::Error {
                    code: "duplicate_label",
                    message: "label is already in use".into(),
                },
                Ok((label, kind)) => {
                    let (ours, theirs) = match UnixStream::pair() {
                        Ok(pair) => pair,
                        Err(e) => {
                            return BusReply::Error {
                                code: "internal",
                                message: e.to_string(),
                            }
                        }
                    };
                    let client = match dh.insert_client(ours, Arc::new(state.client_state())) {
                        Ok(client) => client,
                        Err(e) => {
                            return BusReply::Error {
                                code: "internal",
                                message: e.to_string(),
                            }
                        }
                    };
                    let id = client.id();
                    println!("CONTROL_CREATE_CLIENT label={label} kind={}", kind.as_str());
                    state.label_client(id.clone(), label.clone());
                    if kind == Kind::Launcher {
                        state.trust_launcher(id.clone());
                        self.launcher = Some(id.clone());
                    }
                    self.created.push((id, label, kind));
                    BusReply::Fd {
                        payload: json!({}),
                        fd: OwnedFd::from(theirs),
                    }
                }
            },
            "activate_app" => match msg.payload.get("label").and_then(Value::as_str) {
                Some(label)
                    if parse_create_client(&json!({"label": label, "kind": "app"})).is_ok() =>
                {
                    match state.activate_app(label) {
                        Ok(()) => BusReply::Ok(json!({})),
                        Err(reason) => BusReply::Error {
                            code: reason,
                            message: reason.into(),
                        },
                    }
                }
                _ => BusReply::Error {
                    code: "bad_request",
                    message: "invalid label".into(),
                },
            },
            _ => BusReply::Error {
                code: "unknown_op",
                message: "unknown op".into(),
            },
        }
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.rx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn sleep_stop(dur: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + dur;
    while !stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let step = (deadline - now).min(SLICE);
        thread::sleep(step);
    }
}

fn bus_loop(
    path: PathBuf,
    broker_uid: u32,
    tx: calloop::channel::Sender<BusRequest>,
    stop: Arc<AtomicBool>,
) {
    let mut bus =
        ReconnectingBus::new(&path, COMPOSITOR_ID, broker_uid, ReconnectPolicy::default());
    let mut last_state: Option<Result<(), String>> = None;
    let log_connected = |last: &mut Option<Result<(), String>>| {
        if *last != Some(Ok(())) {
            println!("CONTROL_BUS_CONNECTED");
            *last = Some(Ok(()));
        }
    };
    let log_error = |last: &mut Option<Result<(), String>>, err: String| {
        if last.as_ref() != Some(&Err(err.clone())) {
            eprintln!("CONTROL_BUS_ERROR {err}");
            *last = Some(Err(err));
        }
    };

    while !stop.load(Ordering::SeqCst) {
        match bus.ensure_connected() {
            Ok(ConnectState::Connected | ConnectState::Reconnected) => {
                log_connected(&mut last_state);
            }
            Ok(ConnectState::AlreadyConnected) => {}
            Ok(ConnectState::Backoff(rem)) => {
                sleep_stop(rem, &stop);
                continue;
            }
            Err(err) => {
                log_error(&mut last_state, err.to_string());
                let wait = bus.retry_after().unwrap_or(Duration::from_secs(1));
                sleep_stop(wait, &stop);
                continue;
            }
        }

        match bus.recv(RECV_TIMEOUT) {
            Err(IpcError::Timeout) => continue,
            Err(err) => {
                log_error(&mut last_state, err.to_string());
                continue;
            }
            Ok((generation, msg)) => {
                if msg.kind != FrameKind::Request {
                    continue;
                }
                let (reply_tx, reply_rx) = mpsc::sync_channel::<BusReply>(1);
                if tx
                    .send(BusRequest {
                        message: msg.clone(),
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    break;
                }
                let deadline = Instant::now() + REPLY_TIMEOUT;
                let reply = loop {
                    if stop.load(Ordering::SeqCst) {
                        break None;
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        break None;
                    }
                    match reply_rx.recv_timeout((deadline - now).min(SLICE)) {
                        Ok(reply) => break Some(reply),
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break None,
                    }
                };
                if let Some(reply) = reply {
                    match reply {
                        BusReply::Ok(payload) => {
                            let _ = bus.reply(generation, &msg, payload);
                        }
                        BusReply::Error { code, message } => {
                            let _ = bus.reply_error(generation, &msg, code, &message);
                        }
                        BusReply::Fd { payload, fd } => {
                            let _ = bus.reply_with_fd(generation, &msg, payload, Some(fd.as_fd()));
                            drop(fd);
                        }
                    }
                }
            }
        }
    }
    bus.disconnect();
}

fn parse_create_client(payload: &Value) -> Result<(String, Kind), &'static str> {
    let label = payload
        .get("label")
        .and_then(Value::as_str)
        .ok_or("label must be a string")?;
    let valid = !label.is_empty()
        && label.len() <= MAX_LABEL
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return Err("label must be 1-64 bytes of [A-Za-z0-9._-]");
    }
    let kind = match payload.get("kind").and_then(Value::as_str) {
        Some("launcher") => Kind::Launcher,
        Some("app") => Kind::App,
        _ => return Err("kind must be launcher or app"),
    };
    Ok((label.to_owned(), kind))
}

#[cfg(test)]
mod tests {
    use super::*;
    use albox_compositor_core::{Chord, Recovery, SharedState};
    use albox_ipc::broker::{Broker, BrokerConfig};
    use albox_ipc::BusClient;
    use smithay::backend::input::KeyState;
    use smithay::reexports::wayland_server::Display;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    const OTHER_ID: &str = "com.albox.system.other";

    fn my_uid() -> u32 {
        // SAFETY: getuid never fails.
        unsafe { libc::getuid() }
    }

    fn write_file_0644(path: &std::path::Path, content: &str) {
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    fn start_test_broker(
        dir: &std::path::Path,
        bus_path: &std::path::Path,
        with_policy: bool,
    ) -> Broker {
        let uid = my_uid();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        let identity_dir = dir.join("identity.d");
        let interface_dir = dir.join("interfaces");
        let acl_dir = dir.join("acl.d");
        for d in [&identity_dir, &interface_dir, &acl_dir] {
            fs::create_dir_all(d).unwrap();
            fs::set_permissions(d, fs::Permissions::from_mode(0o755)).unwrap();
        }
        for (name, id) in [
            ("com.albox.system.compositor.toml", COMPOSITOR_ID),
            ("com.albox.system.dispatcher.toml", DISPATCHER_ID),
            ("com.albox.system.other.toml", OTHER_ID),
        ] {
            write_file_0644(
                &identity_dir.join(name),
                &format!("id = \"{id}\"\nexe = \"/bin/true\"\nuid = {uid}\n"),
            );
        }
        let mut cfg = BrokerConfig::new(bus_path, &identity_dir);
        cfg.root_uid = uid;
        cfg.trusted_owner = uid;
        if with_policy {
            write_file_0644(
                &interface_dir.join("com.albox.system.compositor.interface.toml"),
                include_str!("../../../files/albox-ipc/com.albox.system.compositor.interface.toml"),
            );
            write_file_0644(
                &acl_dir.join("com.albox.system.compositor.acl.toml"),
                include_str!("../../../files/albox-ipc/com.albox.system.compositor.acl.toml"),
            );
            cfg.interface_dir = Some(interface_dir);
            cfg.acl_dir = Some(acl_dir);
        }
        Broker::start(cfg).unwrap()
    }

    struct Rig {
        display: Display<AlboxState>,
        state: AlboxState,
        control: Control,
        bus_path: PathBuf,
        dir: tempfile::TempDir,
        broker: Option<Broker>,
    }

    fn rig(with_policy: bool) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let bus_path = dir.path().join("ipc-broker.sock");
        let broker = start_test_broker(dir.path(), &bus_path, with_policy);
        let display = Display::<AlboxState>::new().unwrap();
        let state = AlboxState::new(&display.handle(), SharedState::new());
        let control = Control::start(&ControlConfig {
            bus: bus_path.clone(),
            broker_uid: Some(my_uid()),
        })
        .unwrap();
        Rig {
            display,
            state,
            control,
            bus_path,
            dir,
            broker: Some(broker),
        }
    }

    impl Rig {
        fn pump(&mut self) {
            let mut dh = self.display.handle();
            self.control.pump(&mut dh, &mut self.state);
            self.display.dispatch_clients(&mut self.state).unwrap();
            self.display.flush_clients().unwrap();
            self.state.drain_disconnects();
        }

        /// Run `f` on a client thread while pumping the compositor.
        fn run<T: Send + 'static>(&mut self, f: impl FnOnce(PathBuf) -> T + Send + 'static) -> T {
            let (tx, rx) = mpsc::channel();
            let path = self.bus_path.clone();
            let handle = thread::spawn(move || {
                let out = f(path);
                tx.send(()).unwrap();
                out
            });
            loop {
                match rx.try_recv() {
                    Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
                    Err(mpsc::TryRecvError::Empty) => {
                        self.pump();
                        thread::sleep(Duration::from_millis(2));
                    }
                }
            }
            handle.join().unwrap()
        }

        fn restart_broker(&mut self, with_policy: bool) {
            if let Some(b) = self.broker.take() {
                b.shutdown();
            }
            let _ = fs::remove_file(&self.bus_path);
            self.broker = Some(start_test_broker(
                self.dir.path(),
                &self.bus_path,
                with_policy,
            ));
        }
    }

    fn connect_as(path: &std::path::Path, id: &str) -> BusClient {
        BusClient::connect(path, id, Duration::from_secs(3), my_uid()).unwrap()
    }

    fn request_retry(c: &mut BusClient, op: &str, payload: Value) -> Result<Value, String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match c.request(COMPOSITOR_ID, op, payload.clone(), Duration::from_secs(2)) {
                Ok(msg) => return Ok(msg.payload),
                Err(IpcError::Remote { code, .. })
                    if code == "target_unavailable" && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(IpcError::Remote { code, .. }) => return Err(code),
                Err(e) => panic!("unexpected ipc error: {e}"),
            }
        }
    }

    fn create_client(c: &mut BusClient, label: &str, kind: &str) -> Result<OwnedFd, String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match c.request_with_fd(
                COMPOSITOR_ID,
                "create_client",
                json!({ "label": label, "kind": kind }),
                Duration::from_secs(2),
            ) {
                Ok(got) => {
                    return match got.fd {
                        Some(fd) => Ok(fd),
                        None => Err(got.message.payload["code"].as_str().unwrap().to_owned()),
                    };
                }
                Err(IpcError::Remote { code, .. })
                    if code == "target_unavailable" && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(IpcError::Remote { code, .. }) => return Err(code),
                Err(e) => panic!("unexpected ipc error: {e}"),
            }
        }
    }

    fn list_clients(c: &mut BusClient) -> Value {
        request_retry(c, "list_clients", json!({})).expect("list_clients reply")
    }

    #[test]
    fn no_control_sock_created_and_non_dispatcher_rejected() {
        // Broker ACL rejects non-dispatcher when policy is on.
        let mut rig_policy = rig(true);
        let control_sock = rig_policy.dir.path().join("control.sock");
        let denied_acl = rig_policy.run(|path| {
            let mut other = connect_as(&path, OTHER_ID);
            request_retry(&mut other, "list_clients", json!({})).unwrap_err()
        });
        assert_eq!(denied_acl, "permission_denied");
        assert!(!control_sock.exists(), "control.sock must not be created");

        // Compositor itself rejects non-dispatcher even when broker policy is off.
        let mut rig_open = rig(false);
        let (denied_list, denied_create, denied_act) = rig_open.run(|path| {
            let mut other = connect_as(&path, OTHER_ID);
            let l = request_retry(&mut other, "list_clients", json!({})).unwrap_err();
            let m = create_client(&mut other, "app", "app").unwrap_err();
            let a =
                request_retry(&mut other, "activate_app", json!({ "label": "app" })).unwrap_err();
            (l, m, a)
        });
        assert_eq!(denied_list, "permission_denied");
        assert_eq!(denied_create, "permission_denied");
        assert_eq!(denied_act, "permission_denied");
    }

    #[test]
    fn control_activate_accepts_a_windowless_app_and_rejects_unknown_duplicate_and_launcher() {
        let mut rig = rig(true);
        let results = rig.run(|path| {
            let mut c = connect_as(&path, DISPATCHER_ID);
            let _launcher = create_client(&mut c, "launcher", "launcher").unwrap();
            let _app = create_client(&mut c, "app", "app").unwrap();
            let duplicate = create_client(&mut c, "app", "app").unwrap_err();
            let cross_kind = create_client(&mut c, "launcher", "app").unwrap_err();
            let request = |c: &mut BusClient, label| {
                request_retry(c, "activate_app", json!({"label": label}))
            };
            (
                duplicate,
                cross_kind,
                request(&mut c, "unknown").unwrap_err(),
                request(&mut c, "app").unwrap(),
                request(&mut c, "launcher").unwrap_err(),
            )
        });
        let (duplicate, cross_kind, unknown, windowless, launcher) = results;
        assert_eq!(duplicate, "duplicate_label");
        assert_eq!(cross_kind, "duplicate_label");
        assert_eq!(unknown, "app_unavailable");
        assert_eq!(windowless, json!({}));
        assert_eq!(launcher, "app_unavailable");
        assert!(rig
            .state
            .shared
            .events()
            .iter()
            .all(|event| !event.starts_with("CONTROL_APP_")));
    }

    #[test]
    fn list_clients_and_epoch_survive_broker_restart() {
        let mut r1 = rig(true);
        let epoch = r1.control.epoch();
        let (empty, with_clients) = r1.run(|path| {
            let mut c = connect_as(&path, DISPATCHER_ID);
            let empty = list_clients(&mut c);
            let _l = create_client(&mut c, "launcher", "launcher").unwrap();
            let _a = create_client(&mut c, "app-1", "app").unwrap();
            let with_clients = list_clients(&mut c);
            // Keep both fds alive on the compositor side by leaking? No, drop returns them,
            // so verify before returning.
            (empty, with_clients)
        });
        assert_eq!(empty, json!({ "epoch": epoch, "clients": [] }));
        assert_eq!(
            with_clients,
            json!({
                "epoch": epoch,
                "clients": [
                    { "label": "launcher", "kind": "launcher" },
                    { "label": "app-1", "kind": "app" },
                ]
            })
        );

        let mut rig2 = rig(true);
        assert_ne!(
            rig2.control.epoch(),
            epoch,
            "a new compositor start gets a new epoch"
        );
        // Create clients while keeping their fds open on a background thread across
        // both dispatcher disconnect and broker restart.
        let (hold_tx, hold_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let path2 = rig2.bus_path.clone();
        let holder = thread::spawn(move || {
            let mut c = connect_as(&path2, DISPATCHER_ID);
            let _l = create_client(&mut c, "launcher", "launcher").unwrap();
            let _a = create_client(&mut c, "app-1", "app").unwrap();
            drop(c); // dispatcher disconnects; clients stay alive!
            ready_tx.send(()).unwrap();
            hold_rx.recv().unwrap();
            drop((_l, _a));
        });
        while ready_rx.try_recv().is_err() {
            rig2.pump();
            thread::sleep(Duration::from_millis(2));
        }
        let epoch2 = rig2.control.epoch();
        // Dispatcher disconnected: clients survive and duplicates/launcher_exists hold.
        let (after_disp, dup_disp, launch_disp) = rig2.run(|path| {
            let mut c = connect_as(&path, DISPATCHER_ID);
            let list = list_clients(&mut c);
            let dup = create_client(&mut c, "app-1", "app").unwrap_err();
            let l2 = create_client(&mut c, "launcher-2", "launcher").unwrap_err();
            (list, dup, l2)
        });
        assert_eq!(after_disp["epoch"], epoch2);
        assert_eq!(after_disp["clients"].as_array().unwrap().len(), 2);
        assert_eq!(dup_disp, "duplicate_label");
        assert_eq!(launch_disp, "launcher_exists");
        assert!(rig2.state.shell.trusted_identity().is_some());

        // Restart broker on the same socket path: clients survive, epoch unchanged.
        rig2.restart_broker(true);
        let (after_broker, dup_broker, launch_broker) = rig2.run(|path| {
            let mut c = connect_as(&path, DISPATCHER_ID);
            let list = list_clients(&mut c);
            let dup = create_client(&mut c, "app-1", "app").unwrap_err();
            let l2 = create_client(&mut c, "launcher-2", "launcher").unwrap_err();
            (list, dup, l2)
        });
        assert_eq!(after_broker["epoch"], epoch2);
        assert_eq!(after_broker["clients"].as_array().unwrap().len(), 2);
        assert_eq!(dup_broker, "duplicate_label");
        assert_eq!(launch_broker, "launcher_exists");
        assert!(rig2.state.shell.trusted_identity().is_some());

        hold_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn managed_label_deny() {
        let mut rig = rig(true);
        let (second, bad_label, bad_kind, unknown_op) = rig.run(|path| {
            let mut c = connect_as(&path, DISPATCHER_ID);
            let _l = create_client(&mut c, "launcher", "launcher").unwrap();
            let second = create_client(&mut c, "launcher2", "launcher").unwrap_err();
            let bad_label = create_client(&mut c, "bad label!", "app").unwrap_err();
            let bad_kind = create_client(&mut c, "x", "root").unwrap_err();
            let unknown_op = request_retry(&mut c, "no_such_op", json!({})).unwrap_err();
            (second, bad_label, bad_kind, unknown_op)
        });
        assert_eq!(second, "launcher_exists");
        assert_eq!(bad_label, "bad_request");
        assert_eq!(bad_kind, "bad_request");
        assert_eq!(unknown_op, "unknown_op");
    }

    #[test]
    fn launcher_disconnect_frees_slot() {
        let mut rig = rig(true);
        let (drop_tx, drop_rx) = mpsc::channel();
        let (retry_tx, retry_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let path = rig.bus_path.clone();
        let handle = thread::spawn(move || {
            let mut c = connect_as(&path, DISPATCHER_ID);
            let launcher = create_client(&mut c, "launcher", "launcher").unwrap();
            drop_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(launcher);
            retry_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let again = create_client(&mut c, "launcher-again", "launcher").unwrap();
            done_tx.send(Ok::<(), String>(())).unwrap();
            // Keep launcher-again fd open until after the main thread asserts.
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(again);
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while rig.state.shell.trusted_identity().is_none() {
            assert!(
                Instant::now() < deadline,
                "launcher create_client was not processed"
            );
            rig.pump();
            thread::sleep(Duration::from_millis(2));
        }
        drop_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while rig.state.shell.trusted_identity().is_some() {
            assert!(
                Instant::now() < deadline,
                "launcher disconnect did not clear trusted identity"
            );
            rig.pump();
            thread::sleep(Duration::from_millis(2));
        }
        retry_tx.send(()).unwrap();
        let result = loop {
            match done_rx.try_recv() {
                Ok(result) => break result,
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("create_client worker disconnected")
                }
                Err(mpsc::TryRecvError::Empty) => {
                    rig.pump();
                    thread::sleep(Duration::from_millis(2));
                }
            }
        };
        assert!(
            result.is_ok(),
            "launcher slot freed on disconnect: {result:?}"
        );
        assert!(rig.state.shell.trusted_identity().is_some());
        release_tx.send(()).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn launcher_label_focus() {
        let mut rig = rig(true);
        let (created_tx, created_rx) = mpsc::channel::<&'static str>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let path = rig.bus_path.clone();
        let handle = thread::spawn(move || {
            let mut c = connect_as(&path, DISPATCHER_ID);
            let _app = create_client(&mut c, "app-1", "app").unwrap();
            created_tx.send("app").unwrap();
            release_rx.recv().unwrap();
            let _launcher = create_client(&mut c, "launcher", "launcher").unwrap();
            created_tx.send("launcher").unwrap();
            release_rx.recv().unwrap();
            let _app2 = create_client(&mut c, "app-2", "app").unwrap();
            created_tx.send("app2").unwrap();
            release_rx.recv().unwrap();
        });
        let wait_for = |rig: &mut Rig, want: &str| {
            let got = loop {
                rig.pump();
                if let Ok(got) = created_rx.try_recv() {
                    break got;
                }
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(got, want);
            for _ in 0..5 {
                rig.pump();
            }
        };
        wait_for(&mut rig, "app");
        assert!(!rig.state.is_kiosk(), "an app client never takes the kiosk");
        assert!(rig.state.shell.trusted_identity().is_none());
        release_tx.send(()).unwrap();
        wait_for(&mut rig, "launcher");
        assert!(rig.state.is_kiosk(), "launcher-kind client is the kiosk");
        let launcher = rig
            .state
            .shell
            .trusted_identity()
            .expect("launcher trusted");
        release_tx.send(()).unwrap();
        wait_for(&mut rig, "app2");
        assert_eq!(
            rig.state.shell.trusted_identity(),
            Some(launcher),
            "a later app does not replace the launcher"
        );
        release_tx.send(()).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn recovery_chord_works_with_hanging_broker() {
        let dir = tempfile::tempdir().unwrap();
        let bus_path = dir.path().join("hanging-broker.sock");
        let flag = dir.path().join("stop");
        let listener = UnixListener::bind(&bus_path).unwrap();
        let stop_accept = Arc::new(AtomicBool::new(false));
        let sa = stop_accept.clone();
        let accept_thread = thread::spawn(move || {
            let mut conns = Vec::new();
            listener.set_nonblocking(true).unwrap();
            while !sa.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => conns.push(stream),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            drop(conns);
        });

        let display = Display::<AlboxState>::new().unwrap();
        let mut state = AlboxState::new(&display.handle(), SharedState::new());
        state.recovery = Some(Recovery::new(
            Chord::parse("ctrl+alt+shift+esc").unwrap(),
            flag.clone(),
        ));
        let mut control = Control::start(&ControlConfig {
            bus: bus_path,
            broker_uid: Some(my_uid()),
        })
        .unwrap();

        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(1100) {
            let t0 = Instant::now();
            control.pump(&mut display.handle(), &mut state);
            assert!(
                t0.elapsed() < Duration::from_millis(100),
                "pump blocked for {:?}",
                t0.elapsed()
            );
            thread::sleep(Duration::from_millis(10));
        }

        for code in [29, 56, 42, 1] {
            albox_compositor_core::dispatch_evdev_key(&mut state, code, KeyState::Pressed, 0);
        }
        assert!(state.stop_requested);
        assert!(flag.exists());

        let drop_start = Instant::now();
        drop(control);
        assert!(
            drop_start.elapsed() < Duration::from_secs(2),
            "Control::drop took {:?}",
            drop_start.elapsed()
        );
        stop_accept.store(true, Ordering::SeqCst);
        accept_thread.join().unwrap();
    }
}
