#!/usr/bin/env bash
set -eu

cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"

launcher=${ALBOX_SLINT_LAUNCHER:-}
case "$launcher" in
  /*) ;;
  *) echo "ALBOX_SLINT_LAUNCHER must be an absolute path" >&2; exit 1 ;;
esac
[ -x "$launcher" ] || { echo "launcher not executable: $launcher" >&2; exit 1; }

if [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
  echo "no parent display (DISPLAY or WAYLAND_DISPLAY); Slint host smoke not run" >&2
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
compositor_bin="$CARGO_TARGET_DIR/debug/albox-compositor"

runtime=$(mktemp -d "${TMPDIR:-/tmp}/albox-slint-host.XXXXXX")
chmod 700 "$runtime"
mkdir -p "$runtime/data" "$runtime/log" "$runtime/run"
fifo="$runtime/key.fifo"
mkfifo "$fifo"
exec 9<>"$fifo"
compositor_log="$runtime/compositor.log"
compositor_pid=""
child_pid=""

cleanup() {
  if [ -n "$compositor_pid" ] && kill -0 "$compositor_pid" 2>/dev/null; then
    kill -9 "$compositor_pid" 2>/dev/null || true
    wait "$compositor_pid" 2>/dev/null || true
  fi
  if [ -n "$child_pid" ] && kill -0 "$child_pid" 2>/dev/null; then
    kill -9 "$child_pid" 2>/dev/null || true
    wait "$child_pid" 2>/dev/null || true
  fi
  exec 9>&-
  if [ "${ALBOX_SMOKE_KEEP_RUNTIME:-}" = 1 ]; then
    echo "SMOKE_RUNTIME=$runtime" >&2
  else
    rm -rf "$runtime"
  fi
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

nonblank_trusted_frame() {
  python3 - "$compositor_log" <<'PY'
import re
import sys
from pathlib import Path
text = Path(sys.argv[1]).read_text(errors="replace")
if not re.search(r"LAUNCHER_SPAWNED pid=\d+", text):
    sys.exit(1)
for value in re.findall(r"HOST_LAUNCHER_PRESENTED pixel=([0-9a-f]{8})", text):
    red, green, blue, alpha = (int(value[i:i + 2], 16) for i in (0, 2, 4, 6))
    if (red, green, blue) != (0, 0, 0) and alpha != 0:
        legacy = f"COMPOSITOR_FRAME_RENDERED pixel={value}"
        if legacy in text:
            sys.exit(0)
sys.exit(1)
PY
}

wrapper="$runtime/launcher.sh"
cat >"$wrapper" <<EOF
#!/bin/sh
export ALBOX_WAYLAND_SMOKE=1 SLINT_BACKEND=winit-software
export ALBOX_DATA_ROOT="$runtime/data" ALBOX_LOG_DIR="$runtime/log" ALBOX_PID_DIR="$runtime/run"
exec "$launcher"
EOF
chmod 700 "$wrapper"

helper="$runtime/helper.sh"
printf '#!/bin/sh\nexec sleep 600\n' >"$helper"
chmod 700 "$helper"
cat >"$runtime/compositor.toml" <<EOF
[[apps]]
command = "$wrapper"
restart = "always"

[[apps]]
command = "$helper"
restart = "always"
EOF
unset ALBOX_LAUNCHER ALBOX_KIOSK_LAUNCHER ALBOX_BOARD_CLIENT ALBOX_TRUST_FIRST_CLIENT ALBOX_LAUNCHER_ARGS
export ALBOX_COMPOSITOR_CONFIG="$runtime/compositor.toml"

if [ -n "${DISPLAY:-}" ]; then
  env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET XDG_RUNTIME_DIR="$runtime" \
    ALBOX_HOST_KEY_FD=9 "$compositor_bin" >"$compositor_log" 2>&1 &
else
  env -u WAYLAND_SOCKET XDG_RUNTIME_DIR="$runtime" WAYLAND_DISPLAY="$parent_socket" \
    ALBOX_HOST_KEY_FD=9 "$compositor_bin" >"$compositor_log" 2>&1 &
fi
compositor_pid=$!

socket="$runtime/albox-compositor-0"
for _ in $(seq 1 200); do
  [ -S "$socket" ] && break
  kill -0 "$compositor_pid" 2>/dev/null || break
  sleep 0.05
done
[ -S "$socket" ] || { echo "compositor socket never appeared" >&2; cat "$compositor_log" >&2; exit 1; }

wait_for_marker "$compositor_log" 'LAUNCHER_SPAWNED pid=' 200 || {
  echo "launcher was not spawned" >&2
  cat "$compositor_log" >&2; exit 1
}
child_pid=$(sed -n 's/.*LAUNCHER_SPAWNED pid=\([0-9][0-9]*\).*/\1/p' "$compositor_log" | head -1)
case "$child_pid" in
  ''|*[!0-9]*) echo "no launcher pid" >&2; cat "$compositor_log" >&2; exit 1 ;;
esac

for _ in $(seq 1 600); do
  kill -0 "$compositor_pid" 2>/dev/null || { echo "compositor died before frame" >&2; cat "$compositor_log" >&2; exit 1; }
  kill -0 "$child_pid" 2>/dev/null || { echo "launcher died before frame" >&2; cat "$compositor_log" >&2; exit 1; }
  nonblank_trusted_frame && break
  sleep 0.05
done
nonblank_trusted_frame || {
  echo "no nonblank trusted host-presented frame before key injection" >&2
  cat "$compositor_log" >&2; exit 1
}

send_key 106 1
sleep 0.08
send_key 106 0
for _ in $(seq 1 200); do
  kill -0 "$child_pid" 2>/dev/null || { echo "launcher died after key" >&2; cat "$compositor_log" >&2; exit 1; }
  grep -q 'LAUNCHER_FOCUS_MOVED 0->1' "$compositor_log" 2>/dev/null && break
  sleep 0.05
done
grep -q 'LAUNCHER_FOCUS_MOVED 0->1' "$compositor_log" || {
  echo "wl_keyboard RIGHT did not move launcher focus" >&2
  cat "$compositor_log" >&2; exit 1
}

kill -TERM "$compositor_pid" 2>/dev/null || true
for _ in $(seq 1 100); do
  kill -0 "$compositor_pid" 2>/dev/null || break
  sleep 0.05
done
if kill -0 "$compositor_pid" 2>/dev/null; then
  echo "compositor did not exit on SIGTERM" >&2
  cat "$compositor_log" >&2; exit 1
fi
wait "$compositor_pid" 2>/dev/null || true
compositor_pid=""

for _ in $(seq 1 100); do
  kill -0 "$child_pid" 2>/dev/null || break
  sleep 0.05
done
if kill -0 "$child_pid" 2>/dev/null; then
  echo "launcher child survived graceful compositor shutdown" >&2
  exit 1
fi
wait "$child_pid" 2>/dev/null || true
child_pid=""
grep -q 'LAUNCHER_REAPED' "$compositor_log" || {
  echo "no bounded child reaping proof" >&2
  cat "$compositor_log" >&2; exit 1
}

grep -q 'APP_REAPED index=1 ' "$compositor_log" || {
  echo "helper was not reaped on shutdown" >&2
  cat "$compositor_log" >&2; exit 1
}

echo HOST_SLINT_FOCUS_OK
