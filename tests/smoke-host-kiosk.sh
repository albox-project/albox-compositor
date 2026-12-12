#!/usr/bin/env bash
set -u

cd "$(dirname "$0")/.." || exit 1
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"

if [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
  echo "no parent display (DISPLAY or WAYLAND_DISPLAY); kiosk host smoke not run" >&2
  exit 1
fi

cargo build -q -p albox-compositor --features host || exit 1
cargo build -q -p albox-smoke-tests --bin kiosk-client || exit 1
compositor_bin="$CARGO_TARGET_DIR/debug/albox-compositor"
launcher_bin="$CARGO_TARGET_DIR/debug/kiosk-client"

runtime=$(mktemp -d "${TMPDIR:-/tmp}/albox-kiosk-smoke.XXXXXX") || exit 1
chmod 700 "$runtime" || exit 1
fifo="$runtime/key.fifo"
mkfifo "$fifo" || exit 1
exec 9<>"$fifo" || exit 1
compositor_log="$runtime/compositor.log"
restart_log="$runtime/restart.log"
compositor_pid=""
restart_pid=""

cleanup() {
  [ -n "$restart_pid" ] && kill "$restart_pid" 2>/dev/null
  [ -n "$compositor_pid" ] && kill "$compositor_pid" 2>/dev/null
  wait "$restart_pid" 2>/dev/null
  wait "$compositor_pid" 2>/dev/null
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

unset WAYLAND_DISPLAY
XDG_RUNTIME_DIR="$runtime" ALBOX_HOST_KEY_FD=9 ALBOX_LAUNCHER="$launcher_bin" ALBOX_HEADLESS_HOST=1 ALBOX_TRUST_FIRST_CLIENT=1 \
  "$compositor_bin" >"$compositor_log" 2>&1 &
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
grep -q 'CLIENT_KEY_PRESSED 102' "$compositor_log" && { echo "HOME leaked to client" >&2; exit 1; }
grep -q 'CLIENT_KEYBOARD_ENTER' "$compositor_log" || { echo "no client-observed keyboard enter" >&2; exit 1; }
grep -q 'COMPOSITOR_FRAME_RENDERED pixel=00ff40ff' "$compositor_log" || {
  echo "compositor did not render trusted launcher pixel" >&2
  cat "$compositor_log" >&2; exit 1
}

# Launcher exit clears focus; no fallback client is rendered or focused.
launcher_pid=$(pgrep -f "$launcher_bin" | head -1 || true)
[ -n "$launcher_pid" ] && kill "$launcher_pid" 2>/dev/null
sleep 0.3
grep -q 'CLIENT_KEYBOARD_LEAVE' "$compositor_log" || {
  echo "no observed focus loss on launcher exit" >&2
  cat "$compositor_log" >&2; exit 1
}

# Trusted relaunch: client-observed fresh keyboard enter and keys.
XDG_RUNTIME_DIR="$runtime" WAYLAND_DISPLAY=albox-compositor-0 ALBOX_TRUST_FIRST_CLIENT=1 \
  "$launcher_bin" >"$restart_log" 2>&1 &
restart_pid=$!
for code in 103 28 1; do
  send_key "$code" 1
  sleep 0.08
  send_key "$code" 0
  sleep 0.08
done
wait_for_marker "$compositor_log" 'KIOSK_CLIENT_OK' 400 || {
  echo "launcher restart did not complete kiosk focus checks" >&2
  cat "$restart_log" >&2; cat "$compositor_log" >&2; exit 1
}

echo KIOSK_FOCUS_OK
