//! Development helper: create one Wayland client fd over the IPC broker bus,
//! run a program with `WAYLAND_SOCKET=3`, and wait for it to exit.

use std::env;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use albox_ipc::broker::{read_broker_uid, Broker, BrokerConfig, BROKER_UID_FILE, DISPATCHER_ID};
use albox_ipc::{BusClient, Error as IpcError};

const DEFAULT_BUS: &str = "/run/albox/ipc-broker.sock";
const COMPOSITOR_ID: &str = "com.albox.system.compositor";

fn usage() -> ! {
    eprintln!(
        "usage: create-client-run [--bus <path>] [--broker-uid <uid>] [--in-process-broker] --label <label> --kind <kind> -- <program> [args...]"
    );
    std::process::exit(2);
}

struct Args {
    bus: PathBuf,
    broker_uid: Option<u32>,
    in_process_broker: bool,
    label: String,
    kind: String,
    program: String,
    args: Vec<String>,
}

fn parse_args() -> Args {
    let mut bus = PathBuf::from(DEFAULT_BUS);
    let mut broker_uid = None;
    let mut in_process_broker = false;
    let mut label = None;
    let mut kind = None;
    let mut iter = env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--bus" => bus = PathBuf::from(iter.next().unwrap_or_else(|| usage())),
            "--broker-uid" => {
                let raw = iter.next().unwrap_or_else(|| usage());
                broker_uid = Some(raw.parse::<u32>().unwrap_or_else(|_| usage()));
            }
            "--in-process-broker" => in_process_broker = true,
            "--label" => label = Some(iter.next().unwrap_or_else(|| usage())),
            "--kind" => kind = Some(iter.next().unwrap_or_else(|| usage())),
            "--" => break,
            _ => usage(),
        }
    }
    let Some(program) = iter.next() else {
        usage();
    };
    let args: Vec<String> = iter.collect();
    Args {
        bus,
        broker_uid,
        in_process_broker,
        label: label.unwrap_or_else(|| usage()),
        kind: kind.unwrap_or_else(|| usage()),
        program,
        args,
    }
}

fn my_uid() -> u32 {
    // SAFETY: getuid never fails.
    unsafe { libc::getuid() }
}

fn write_file_0644(path: &std::path::Path, content: &str) -> io::Result<()> {
    fs::write(path, content)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
    Ok(())
}

fn start_in_process_broker(
    bus: &std::path::Path,
) -> Result<(Broker, tempfile::TempDir), Box<dyn std::error::Error>> {
    let uid = my_uid();
    let dir = tempfile::tempdir()?;
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755))?;
    let identity_dir = dir.path().join("identity.d");
    let interface_dir = dir.path().join("interfaces");
    let acl_dir = dir.path().join("acl.d");
    for d in [&identity_dir, &interface_dir, &acl_dir] {
        fs::create_dir_all(d)?;
        fs::set_permissions(d, fs::Permissions::from_mode(0o755))?;
    }
    write_file_0644(
        &identity_dir.join("com.albox.system.dispatcher.toml"),
        &format!("id = \"{DISPATCHER_ID}\"\nexe = \"/bin/true\"\nuid = {uid}\n"),
    )?;
    write_file_0644(
        &identity_dir.join("com.albox.system.compositor.toml"),
        &format!("id = \"{COMPOSITOR_ID}\"\nexe = \"/bin/true\"\nuid = {uid}\n"),
    )?;
    write_file_0644(
        &interface_dir.join("com.albox.system.compositor.interface.toml"),
        include_str!("../../../files/albox-ipc/com.albox.system.compositor.interface.toml"),
    )?;
    write_file_0644(
        &acl_dir.join("com.albox.system.compositor.acl.toml"),
        include_str!("../../../files/albox-ipc/com.albox.system.compositor.acl.toml"),
    )?;
    let mut cfg = BrokerConfig::new(bus, &identity_dir);
    cfg.interface_dir = Some(interface_dir);
    cfg.acl_dir = Some(acl_dir);
    cfg.root_uid = uid;
    cfg.trusted_owner = uid;
    let broker = Broker::start(cfg)?;
    Ok((broker, dir))
}

fn run() -> Result<i32, Box<dyn std::error::Error>> {
    let args = parse_args();
    let _broker_guard = if args.in_process_broker {
        Some(start_in_process_broker(&args.bus)?)
    } else {
        None
    };
    let broker_uid = match args.broker_uid {
        Some(uid) => uid,
        None if args.in_process_broker => my_uid(),
        None => read_broker_uid(BROKER_UID_FILE, 0)?,
    };
    let mut client =
        BusClient::connect(&args.bus, DISPATCHER_ID, Duration::from_secs(5), broker_uid)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let got = loop {
        match client.request_with_fd(
            COMPOSITOR_ID,
            "create_client",
            serde_json::json!({ "label": args.label, "kind": args.kind }),
            Duration::from_secs(2),
        ) {
            Ok(got) => break got,
            Err(IpcError::Remote { code, .. })
                if code == "target_unavailable" && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(IpcError::Remote { code, message }) => {
                eprintln!("create_client refused: {code}: {message}");
                return Ok(1);
            }
            Err(e) => return Err(e.into()),
        }
    };
    let fd = got.fd.ok_or("create_client reply carried no fd")?;
    let raw = fd.as_raw_fd();

    let mut cmd = Command::new(&args.program);
    cmd.args(&args.args)
        .env("WAYLAND_SOCKET", "3")
        .env_remove("WAYLAND_DISPLAY");
    unsafe {
        cmd.pre_exec(move || {
            // albox-ipc receives fds with MSG_CMSG_CLOEXEC.
            if raw == 3 {
                if libc::fcntl(3, libc::F_SETFD, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
            } else if libc::dup2(raw, 3) != 3 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    // Child holds the only client-side Wayland fd.
    drop(fd);
    let status = child.wait()?;
    drop(client);
    if let Some((broker, _dir)) = _broker_guard {
        broker.shutdown();
    }

    Ok(match status.code() {
        Some(code) => code,
        None => 128 + status.signal().unwrap_or(1),
    })
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code as u8),
        Err(error) => {
            eprintln!("create-client-run: {error}");
            ExitCode::from(1)
        }
    }
}
