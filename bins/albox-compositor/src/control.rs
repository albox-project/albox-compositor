//! Managed-mode control socket (see docs/control.md).
//!
//! One trusted peer (the dispatcher, identified by SO_PEERCRED uid only) holds
//! the control connection. It mints labelled Wayland clients over it; when it
//! disconnects every minted client is dropped and the compositor returns to
//! "waiting for control". The module is backend independent: the backend calls
//! [`Control::pump`] from its event loop with the display handle and state.

use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use albox_compositor_core::AlboxState;
use albox_ipc::{Connection, Error as IpcError, Server};
use serde_json::{json, Value};
use smithay::reexports::wayland_server::backend::{ClientId, DisconnectReason};
use smithay::reexports::wayland_server::DisplayHandle;

pub const DEFAULT_SOCKET: &str = "/run/albox-compositor/control.sock";
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_LABEL: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlConfig {
    pub socket: PathBuf,
    /// The only uid allowed to connect (checked via SO_PEERCRED).
    pub uid: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Launcher,
    App,
}

struct Session {
    conn: Connection,
    /// Minted clients with a handle on the compositor end of their socket:
    /// the wayland backend only frees a killed client on its next socket event,
    /// so reset also shuts the socket down to deliver one (and EOF to the peer).
    minted: Vec<(ClientId, UnixStream)>,
    launcher: Option<ClientId>,
}

pub struct Control {
    server: Server,
    uid: u32,
    epoch: u64,
    session: Option<Session>,
}

impl Control {
    pub fn bind(config: &ControlConfig) -> std::io::Result<Self> {
        let dir = config.socket.parent().filter(|d| !d.as_os_str().is_empty());
        if let Some(dir) = dir {
            if !dir.exists() {
                std::fs::create_dir_all(dir)?;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o750))?;
            }
        }
        remove_stale_socket(&config.socket)?;
        let server = Server::bind(&config.socket, IO_TIMEOUT).map_err(to_io)?;
        std::fs::set_permissions(&config.socket, std::fs::Permissions::from_mode(0o600))?;
        // One epoch per compositor start; reconnects within it see the same value.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let epoch = nanos ^ (u64::from(std::process::id()) << 48) | 1;
        Ok(Self {
            server,
            uid: config.uid,
            epoch,
            session: None,
        })
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    #[cfg(test)]
    pub fn connected(&self) -> bool {
        self.session.is_some()
    }

    /// Service the control socket without blocking: handle a pending request or
    /// disconnect on the live session, then accept a new connection if none.
    pub fn pump(&mut self, dh: &mut DisplayHandle, state: &mut AlboxState) {
        self.prune_disconnected(state);
        while let Some(session) = &self.session {
            if !readable(session.conn.stream().as_fd().as_raw_fd()) {
                break;
            }
            match self.handle_request(dh, state) {
                Ok(()) => {}
                Err(_) => {
                    self.reset(dh, state);
                    break;
                }
            }
        }
        if self.session.is_none() {
            self.accept_one();
        }
    }

    /// Forget minted clients after Wayland has processed their disconnects.
    fn prune_disconnected(&mut self, state: &mut AlboxState) {
        state.drain_disconnects();
        if let Some(session) = &mut self.session {
            for (id, _) in &session.minted {
                if state.client_label(id).is_none() {
                    println!("CONTROL_CLIENT_DISCONNECTED id={id:?}");
                }
            }
            session
                .minted
                .retain(|(id, _)| state.client_label(id).is_some());
            if session
                .launcher
                .as_ref()
                .is_some_and(|id| state.client_label(id).is_none())
            {
                session.launcher = None;
            }
        }
    }

    fn accept_one(&mut self) {
        let Ok(conn) = self.server.accept(Duration::from_millis(1)) else {
            return;
        };
        // SO_PEERCRED is the only identity; a foreign uid gets no event at all.
        if conn.peer().uid != self.uid {
            return;
        }
        if conn
            .send_event("ready", json!({ "epoch": self.epoch }))
            .is_err()
        {
            return;
        }
        self.session = Some(Session {
            conn,
            minted: Vec::new(),
            launcher: None,
        });
    }

    fn handle_request(
        &mut self,
        dh: &mut DisplayHandle,
        state: &mut AlboxState,
    ) -> Result<(), IpcError> {
        let session = self.session.as_mut().expect("session checked by caller");
        let got = session.conn.receive()?;
        let msg = got.message;
        // Requests carry no fd; a stray one is closed on drop.
        match msg.op.as_str() {
            "mint_client" => match parse_mint(&msg.payload) {
                Err(why) => session
                    .conn
                    .reply_error(msg.id, &msg.op, "bad_request", why),
                Ok((_, Kind::Launcher)) if session.launcher.is_some() => session.conn.reply_error(
                    msg.id,
                    &msg.op,
                    "launcher_exists",
                    "a launcher is already minted",
                ),
                Ok((label, _)) if state.label_in_use(&label) => session.conn.reply_error(
                    msg.id,
                    &msg.op,
                    "duplicate_label",
                    "label is already minted",
                ),
                Ok((label, kind)) => {
                    let (ours, theirs) = match UnixStream::pair() {
                        Ok(pair) => pair,
                        Err(e) => {
                            return session.conn.reply_error(
                                msg.id,
                                &msg.op,
                                "internal",
                                &e.to_string(),
                            )
                        }
                    };
                    let keep = match ours.try_clone() {
                        Ok(keep) => keep,
                        Err(e) => {
                            return session.conn.reply_error(
                                msg.id,
                                &msg.op,
                                "internal",
                                &e.to_string(),
                            )
                        }
                    };
                    let client = match dh.insert_client(ours, Arc::new(state.client_state())) {
                        Ok(client) => client,
                        Err(e) => {
                            return session.conn.reply_error(
                                msg.id,
                                &msg.op,
                                "internal",
                                &e.to_string(),
                            )
                        }
                    };
                    let id = client.id();
                    if let Err(e) =
                        session
                            .conn
                            .reply(msg.id, &msg.op, json!({}), Some(theirs.as_fd()))
                    {
                        kill(dh, &id, &keep);
                        return Err(e);
                    }
                    println!(
                        "CONTROL_MINT_CLIENT label={label} kind={}",
                        match kind {
                            Kind::Launcher => "launcher",
                            Kind::App => "app",
                        }
                    );
                    state.label_client(id.clone(), label);
                    if kind == Kind::Launcher {
                        state.trust_launcher(id.clone());
                        session.launcher = Some(id.clone());
                    }
                    session.minted.push((id, keep));
                    Ok(())
                }
            },
            "activate_app" => match msg.payload.get("label").and_then(Value::as_str) {
                Some(label) if parse_mint(&json!({"label": label, "kind": "app"})).is_ok() => {
                    match state.activate_app(label) {
                        Ok(()) => session.conn.reply(msg.id, &msg.op, json!({}), None),
                        Err(reason) => session.conn.reply_error(msg.id, &msg.op, reason, reason),
                    }
                }
                _ => session
                    .conn
                    .reply_error(msg.id, &msg.op, "bad_request", "invalid label"),
            },
            "show_error" => match msg.payload.get("reason").and_then(Value::as_str) {
                Some(reason) => {
                    state.show_error(reason);
                    println!("CONTROL_SHOW_ERROR reason={reason}");
                    session.conn.reply(msg.id, &msg.op, json!({}), None)
                }
                None => session.conn.reply_error(
                    msg.id,
                    &msg.op,
                    "bad_request",
                    "reason must be a string",
                ),
            },
            "clear_error" => {
                state.clear_error();
                println!("CONTROL_CLEAR_ERROR");
                session.conn.reply(msg.id, &msg.op, json!({}), None)
            }
            _ => session
                .conn
                .reply_error(msg.id, &msg.op, "unknown_op", "unknown op"),
        }
    }

    /// Control went away: drop every minted client, free the launcher slot.
    fn reset(&mut self, dh: &mut DisplayHandle, state: &mut AlboxState) {
        if let Some(session) = self.session.take() {
            for (id, sock) in &session.minted {
                kill(dh, id, sock);
            }
            state.clear_launcher();
            state.drain_disconnects();
        }
    }
}

fn kill(dh: &mut DisplayHandle, id: &ClientId, sock: &UnixStream) {
    dh.backend_handle()
        .kill_client(id.clone(), DisconnectReason::ConnectionClosed);
    let _ = sock.shutdown(std::net::Shutdown::Both);
}

fn parse_mint(payload: &Value) -> Result<(String, Kind), &'static str> {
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

fn readable(fd: i32) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd; zero timeout never blocks.
    unsafe { libc::poll(&mut pfd, 1, 0) > 0 }
}

/// A leftover socket file from a previous start is removed; a live one is not.
fn remove_stale_socket(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.file_type().is_socket() => {
            if UnixStream::connect(path).is_ok() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "control socket is in use by another compositor",
                ));
            }
            std::fs::remove_file(path)
        }
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "control socket path exists and is not a socket",
        )),
    }
}

fn to_io(e: IpcError) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use albox_compositor_core::SharedState;
    use albox_ipc::Client;
    use smithay::reexports::wayland_server::Display;
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::sync::mpsc;
    use std::thread;

    struct Rig {
        display: Display<AlboxState>,
        state: AlboxState,
        control: Control,
        path: PathBuf,
        _dir: tempfile::TempDir,
    }

    fn my_uid() -> u32 {
        // SAFETY: getuid never fails.
        unsafe { libc::getuid() }
    }

    fn rig(uid: u32) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ctl").join("control.sock");
        let display = Display::<AlboxState>::new().unwrap();
        let state = AlboxState::new(&display.handle(), SharedState::new());
        let control = Control::bind(&ControlConfig {
            socket: path.clone(),
            uid,
        })
        .unwrap();
        Rig {
            display,
            state,
            control,
            path,
            _dir: dir,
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
            let path = self.path.clone();
            let handle = thread::spawn(move || {
                let out = f(path);
                tx.send(()).unwrap();
                out
            });
            while rx.try_recv().is_err() {
                self.pump();
                thread::sleep(Duration::from_millis(2));
            }
            handle.join().unwrap()
        }
    }

    fn connect(path: &Path) -> Client {
        Client::connect(path, Duration::from_secs(3)).unwrap()
    }

    fn mint(c: &mut Client, label: &str, kind: &str) -> Result<OwnedFd, String> {
        let got = c
            .request("mint_client", json!({ "label": label, "kind": kind }))
            .unwrap();
        match got.fd {
            Some(fd) => Ok(fd),
            None => Err(got.message.payload["code"].as_str().unwrap().to_owned()),
        }
    }

    fn epoch_of(c: &mut Client) -> u64 {
        let ev = c.recv_event().unwrap();
        assert_eq!(ev.message.op, "ready");
        ev.message.payload["epoch"].as_u64().unwrap()
    }

    /// True once the compositor has closed its end of the minted connection.
    fn closed(fd: OwnedFd) -> bool {
        let mut stream = UnixStream::from(fd);
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 1];
        matches!(stream.read(&mut buf), Ok(0))
    }

    #[test]
    fn control_activate_rejects_unknown_unmapped_duplicate_and_multiple_toplevels() {
        let mut rig = rig(my_uid());
        let results = rig.run(|path| {
            let mut c = connect(&path);
            epoch_of(&mut c);
            let _launcher = mint(&mut c, "launcher", "launcher").unwrap();
            let _app = mint(&mut c, "app", "app").unwrap();
            let duplicate = mint(&mut c, "app", "app").unwrap_err();
            let cross_kind = mint(&mut c, "launcher", "app").unwrap_err();
            let request = |c: &mut Client, label| {
                c.request("activate_app", json!({"label": label}))
                    .unwrap()
                    .message
                    .payload["code"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            };
            (
                duplicate,
                cross_kind,
                request(&mut c, "unknown"),
                request(&mut c, "app"),
                request(&mut c, "launcher"),
            )
        });
        assert_eq!(
            results,
            (
                "duplicate_label".into(),
                "duplicate_label".into(),
                "app_unavailable".into(),
                "app_unavailable".into(),
                "app_unavailable".into()
            )
        );
        assert!(rig
            .state
            .shared
            .events()
            .iter()
            .all(|event| !event.starts_with("CONTROL_APP_")));
    }

    #[test]
    fn control_ready_epoch() {
        let mut rig = rig(my_uid());
        let epoch = rig.control.epoch();
        let (first, second) = rig.run(|path| {
            let mut a = connect(&path);
            let first = epoch_of(&mut a);
            drop(a);
            let mut b = connect(&path);
            (first, epoch_of(&mut b))
        });
        assert_eq!(first, epoch);
        assert_eq!(second, epoch, "same-process reconnect keeps the epoch");
        let other = rig_epoch_differs();
        assert_ne!(other, epoch, "a new compositor start gets a new epoch");
        println!("CONTROL_READY_EPOCH PASS");
    }

    fn rig_epoch_differs() -> u64 {
        thread::sleep(Duration::from_millis(2));
        rig(my_uid()).control.epoch()
    }

    #[test]
    fn managed_label_deny() {
        // Foreign uid: the configured control uid is not ours, so we are refused.
        let mut rig_foreign = rig(my_uid().wrapping_add(1));
        let refused = rig_foreign.run(|path| {
            let mut c = connect(&path);
            c.recv_event().is_err()
        });
        assert!(refused, "foreign-uid peer must get no ready event");
        assert!(!rig_foreign.control.connected());

        let mut rig = rig(my_uid());
        let (second, bad_label, bad_kind) = rig.run(|path| {
            let mut c = connect(&path);
            epoch_of(&mut c);
            let _l = mint(&mut c, "launcher", "launcher").unwrap();
            let second = mint(&mut c, "launcher2", "launcher").unwrap_err();
            let bad_label = mint(&mut c, "bad label!", "app").unwrap_err();
            let bad_kind = mint(&mut c, "x", "root").unwrap_err();
            (second, bad_label, bad_kind)
        });
        assert_eq!(second, "launcher_exists");
        assert_eq!(bad_label, "bad_request");
        assert_eq!(bad_kind, "bad_request");
        println!("MANAGED_LABEL_DENY PASS");
    }

    #[test]
    fn launcher_disconnect_frees_slot() {
        let mut rig = rig(my_uid());
        let (retry_tx, retry_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let path = rig.path.clone();
        let handle = thread::spawn(move || {
            let mut c = connect(&path);
            epoch_of(&mut c);
            let launcher = mint(&mut c, "launcher", "launcher").unwrap();
            drop(launcher);
            retry_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let result = mint(&mut c, "launcher-again", "launcher").map(|_| ());
            done_tx.send(result).unwrap();
        });
        let mut saw_launcher = false;
        for _ in 0..50 {
            rig.pump();
            if rig.state.shell.trusted_identity().is_some() {
                saw_launcher = true;
            } else if saw_launcher {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(saw_launcher, "launcher mint was processed");
        assert!(
            rig.state.shell.trusted_identity().is_none(),
            "launcher disconnect cleared trusted identity"
        );
        retry_tx.send(()).unwrap();
        let result = loop {
            match done_rx.try_recv() {
                Ok(result) => break result,
                Err(mpsc::TryRecvError::Disconnected) => panic!("mint worker disconnected"),
                Err(mpsc::TryRecvError::Empty) => {
                    rig.pump();
                    thread::sleep(Duration::from_millis(2));
                }
            }
        };
        handle.join().unwrap();
        assert!(
            result.is_ok(),
            "launcher slot freed on disconnect: {result:?}"
        );
        assert!(rig.state.shell.trusted_identity().is_some());
        println!("LAUNCHER_DISCONNECT_FREES_SLOT PASS");
    }

    #[test]
    fn control_disconnect_resets() {
        let mut rig = rig(my_uid());
        let old = rig.run(|path| {
            let mut c = connect(&path);
            epoch_of(&mut c);
            mint(&mut c, "launcher", "launcher").unwrap()
            // control dropped here
        });
        // Let the compositor notice the disconnect.
        for _ in 0..50 {
            rig.pump();
            if !rig.control.connected() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!rig.control.connected());
        assert!(
            rig.state.shell.trusted_identity().is_none(),
            "launcher slot freed"
        );
        let (again, app) = rig.run(|path| {
            let mut c = connect(&path);
            epoch_of(&mut c);
            let l = mint(&mut c, "launcher", "launcher");
            let a = mint(&mut c, "app-1", "app");
            (l.is_ok(), a.is_ok())
        });
        assert!(again && app, "launcher accepted after reconnect");
        assert!(closed(old), "old minted client connection is closed");
        println!("CONTROL_DISCONNECT_RESETS PASS");
    }

    #[test]
    fn error_screen_no_client() {
        let mut rig = rig(my_uid());
        let reason = format!("<b>x</b>\x1b[31m\n{}", "é".repeat(300));
        let (bad, ok) = rig.run(move |path| {
            let mut c = connect(&path);
            epoch_of(&mut c);
            let bad = c.request("show_error", json!({ "reason": 7 })).unwrap();
            let ok = c
                .request("show_error", json!({ "reason": reason }))
                .unwrap();
            (
                bad.message.payload["code"].as_str().map(str::to_owned),
                ok.message.payload,
            )
        });
        assert_eq!(bad.as_deref(), Some("bad_request"));
        assert_eq!(ok, json!({}));
        // No Wayland client exists at all: the compositor owns the screen.
        assert!(rig.state.mapped_surfaces().is_empty());
        let text = rig.state.error_text().expect("error shown").to_owned();
        assert!(
            text.starts_with("<b>x</b>\\x1b[31m\\x0a\\xc3\\xa9"),
            "{text}"
        );
        assert!(text.len() <= albox_compositor_core::error_screen::MAX_REASON_BYTES);
        assert!(text.bytes().all(|b| (0x20..=0x7e).contains(&b)));
        let px = albox_compositor_core::error_screen::render_argb(&text, 320, 240);
        assert!(
            px.chunks_exact(4).any(|p| p[..3] == [0xff; 3]),
            "text drawn"
        );

        rig.run(|path| {
            let mut c = connect(&path);
            epoch_of(&mut c);
            c.request("clear_error", json!({})).unwrap();
        });
        assert!(rig.state.error_text().is_none());
        println!("ERROR_SCREEN_NO_CLIENT PASS");
    }

    #[test]
    fn launcher_label_focus() {
        let mut rig = rig(my_uid());
        let (minted_tx, minted_rx) = mpsc::channel::<&'static str>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let path = rig.path.clone();
        let handle = thread::spawn(move || {
            let mut c = connect(&path);
            epoch_of(&mut c);
            let _app = mint(&mut c, "app-1", "app").unwrap();
            minted_tx.send("app").unwrap();
            release_rx.recv().unwrap();
            let _launcher = mint(&mut c, "launcher", "launcher").unwrap();
            minted_tx.send("launcher").unwrap();
            release_rx.recv().unwrap();
            let _app2 = mint(&mut c, "app-2", "app").unwrap();
            minted_tx.send("app2").unwrap();
            release_rx.recv().unwrap();
        });
        let wait_for = |rig: &mut Rig, want: &str| {
            let got = loop {
                rig.pump();
                if let Ok(got) = minted_rx.try_recv() {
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
        println!("LAUNCHER_LABEL_FOCUS PASS");
    }
}
