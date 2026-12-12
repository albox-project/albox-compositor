#!/usr/bin/env bash
set -eu

cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"

if [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
  echo "no parent display (DISPLAY or WAYLAND_DISPLAY); kiosk host smoke not run" >&2
  exit 1
fi

parent_socket=${WAYLAND_DISPLAY:-}
case "$parent_socket" in
  /*) ;;
  "") ;;
  *) parent_socket="${XDG_RUNTIME_DIR:-}/$parent_socket" ;;
esac
if [ -n "$parent_socket" ] && [ ! -S "$parent_socket" ]; then
  echo "parent Wayland socket does not exist: $parent_socket" >&2
  exit 1
fi

cargo build -q -p albox-compositor --features host
cargo build -q -p albox-smoke-tests --bin kiosk-client
compositor_bin="$CARGO_TARGET_DIR/debug/albox-compositor"
launcher_bin="$CARGO_TARGET_DIR/debug/kiosk-client"

runtime=$(mktemp -d "${TMPDIR:-/tmp}/albox-kiosk-smoke.XXXXXX")
chmod 700 "$runtime"
fifo="$runtime/key.fifo"
mkfifo "$fifo"
exec 9<>"$fifo"
compositor_log="$runtime/compositor.log"
restart_log="$runtime/restart.log"
compositor_pid=""
restart_pid=""

reap() {
  local pid="$1"
  [ -n "$pid" ] || return 0
  kill "$pid" 2>/dev/null || true
  for _ in $(seq 1 60); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.05
  done
  kill -9 "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

cleanup() {
  reap "$restart_pid"
  reap "$compositor_pid"
  exec 9>&-
  rm -rf "$runtime"
}
trap cleanup EXIT

send_key() {
  printf "\\$(printf '%03o' "$1")\\$(printf '%03o' "$2")" >&9
}

wait_for_marker() {
  local log="$1" marker="$2" tries="$3"
  for _ in $(seq 1 "$tries"); do
    grep -q "$marker" "$log" 2>/dev/null && return 0
    sleep 0.05
  done
  return 1
}

# Headless marker is a shm-commit/frame-callback diagnostic, not host presentation.
env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET XDG_RUNTIME_DIR="$runtime" \
  ALBOX_HOST_KEY_FD=9 ALBOX_LAUNCHER="$launcher_bin" ALBOX_HEADLESS_HOST=1 \
  ALBOX_TRUST_FIRST_CLIENT=1 "$compositor_bin" >"$compositor_log" 2>&1 &
compositor_pid=$!

socket="$runtime/albox-compositor-0"
for _ in $(seq 1 200); do
  [ -S "$socket" ] && break
  kill -0 "$compositor_pid" 2>/dev/null || break
  sleep 0.05
done
[ -S "$socket" ] || { echo "compositor socket never appeared" >&2; cat "$compositor_log" >&2; exit 1; }

wait_for_marker "$compositor_log" 'CLIENT_CONFIGURED' 200 || {
  echo "launcher did not receive xdg configure" >&2
  cat "$compositor_log" >&2; exit 1
}

for code in 103 108 105 106 28 1 139; do
  send_key "$code" 1
  sleep 0.08
  send_key "$code" 0
  sleep 0.08
done
for code in 103 28 1; do
  grep -q "CLIENT_KEY_PRESSED $code" "$compositor_log" || {
    echo "no client-observed key $code" >&2
    cat "$compositor_log" >&2; exit 1
  }
done

send_key 102 1
sleep 0.1
send_key 102 0
sleep 0.1
if grep -q 'CLIENT_KEY_PRESSED 102' "$compositor_log"; then
  echo "HOME leaked to client" >&2
  exit 1
fi
grep -q 'CLIENT_KEYBOARD_ENTER' "$compositor_log" || { echo "no client-observed keyboard enter" >&2; exit 1; }
grep -q 'COMPOSITOR_FRAME_RENDERED pixel=00ff40ff' "$compositor_log" || {
  echo "compositor did not render trusted launcher pixel" >&2
  cat "$compositor_log" >&2; exit 1
}

# Launcher exit clears focus; no fallback client is rendered or focused.
launcher_pid=$(sed -n 's/.*LAUNCHER_SPAWNED pid=\([0-9][0-9]*\).*/\1/p' "$compositor_log" | head -1)
case "$launcher_pid" in
  ''|*[!0-9]*) echo "no launcher pid in compositor log" >&2; exit 1 ;;
esac
kill "$launcher_pid" 2>/dev/null || true
sleep 0.3
# A killed client cannot acknowledge wl_keyboard.leave; check the server side.
grep -q 'LAUNCHER_CLEARED focus=false' "$compositor_log" || {
  echo "compositor did not clear launcher trust/focus on exit" >&2
  cat "$compositor_log" >&2; exit 1
}

# Trusted relaunch: client-observed fresh keyboard enter and keys.
env -u WAYLAND_SOCKET XDG_RUNTIME_DIR="$runtime" WAYLAND_DISPLAY=albox-compositor-0 \
  ALBOX_TRUST_FIRST_CLIENT=1 "$launcher_bin" >"$restart_log" 2>&1 &
restart_pid=$!
# Keys sent before the fresh keyboard enter would be dropped; require its enter.
wait_for_marker "$restart_log" 'CLIENT_KEYBOARD_ENTER' 200 || {
  echo "restarted launcher never observed a fresh keyboard enter" >&2
  cat "$restart_log" >&2; cat "$compositor_log" >&2; exit 1
}
kill -0 "$restart_pid" 2>/dev/null || {
  echo "restarted launcher died before key injection" >&2
  cat "$restart_log" >&2; exit 1
}
for code in 103 28 1; do
  send_key "$code" 1
  sleep 0.08
  send_key "$code" 0
  sleep 0.08
done
wait_for_marker "$restart_log" 'KIOSK_CLIENT_OK' 400 || {
  echo "launcher restart did not complete kiosk focus checks" >&2
  cat "$restart_log" >&2; cat "$compositor_log" >&2; exit 1
}
for code in 103 28 1; do
  grep -q "CLIENT_KEY_PRESSED $code" "$restart_log" || {
    echo "restarted launcher missed key $code" >&2
    cat "$restart_log" >&2; exit 1
  }
done

# Fullscreen kiosk sizing: the client followed the 640x360 output configure and
# committed a buffer of exactly that size, for both launches.
for log in "$compositor_log" "$restart_log"; do
  for marker in 'CLIENT_FULLSCREEN_SIZE width=640 height=360' 'CLIENT_BUFFER_COMMITTED width=640 height=360'; do
    grep -q "$marker" "$log" || {
      echo "missing '$marker' in $log" >&2
      cat "$log" >&2; exit 1
    }
  done
done

echo KIOSK_FOCUS_OK
