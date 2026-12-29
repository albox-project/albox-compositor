//! Development helper: mint one Wayland client fd over the compositor control socket,
//! run a program with `WAYLAND_SOCKET=3`, and keep the control socket open until it exits.

use std::env;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Duration;

fn usage() -> ! {
    eprintln!(
        "usage: mint-run --socket <path> --label <label> --kind <kind> -- <program> [args...]"
    );
    std::process::exit(2);
}

struct Args {
    socket: PathBuf,
    label: String,
    kind: String,
    program: String,
    args: Vec<String>,
}

fn parse_args() -> Args {
    let mut socket = None;
    let mut label = None;
    let mut kind = None;
    let mut iter = env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--socket" => socket = Some(PathBuf::from(iter.next().unwrap_or_else(|| usage()))),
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
        socket: socket.unwrap_or_else(|| usage()),
        label: label.unwrap_or_else(|| usage()),
        kind: kind.unwrap_or_else(|| usage()),
        program,
        args,
    }
}

fn run() -> Result<i32, Box<dyn std::error::Error>> {
    let args = parse_args();
    let mut client = albox_ipc::Client::connect(&args.socket, Duration::from_secs(5))?;
    let ready = client.recv_event()?;
    if ready.message.op != "ready" {
        return Err(format!("expected ready event, got {}", ready.message.op).into());
    }
    let got = client.request(
        "mint_client",
        serde_json::json!({ "label": args.label, "kind": args.kind }),
    )?;
    if got.message.kind != albox_ipc::Kind::Reply {
        let code = got
            .message
            .payload
            .get("code")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let message = got
            .message
            .payload
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        eprintln!("mint_client refused: {code}: {message}");
        return Ok(1);
    }
    let fd = got.fd.ok_or("mint_client reply carried no fd")?;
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

    Ok(match status.code() {
        Some(code) => code,
        None => 128 + status.signal().unwrap_or(1),
    })
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code as u8),
        Err(error) => {
            eprintln!("mint-run: {error}");
            ExitCode::from(1)
        }
    }
}
