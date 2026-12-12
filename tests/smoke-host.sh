#!/usr/bin/env bash
set -eu

cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"

if [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
  echo "no parent display (DISPLAY or WAYLAND_DISPLAY); host smoke not run" >&2
  exit 1
fi

parent_socket=${WAYLAND_DISPLAY:-}
case "$parent_socket" in
  /*) ;;
  "") ;;
  *) parent_socket="${XDG_RUNTIME_DIR:-}/$parent_socket" ;;
esac

runtime=$(mktemp -d "${TMPDIR:-/tmp}/albox-smoke.XXXXXX")
chmod 700 "$runtime"
compositor_log="$runtime/compositor.log"
client_log="$runtime/client.log"
compositor_pid=""
client_pid=""

cleanup() {
  [ -z "$client_pid" ] || kill "$client_pid" 2>/dev/null || true
  [ -z "$compositor_pid" ] || kill "$compositor_pid" 2>/dev/null || true
  [ -z "$client_pid" ] || wait "$client_pid" 2>/dev/null || true
  [ -z "$compositor_pid" ] || wait "$compositor_pid" 2>/dev/null || true
  rm -rf "$runtime"
}
trap cleanup EXIT

cargo build -q -p albox-compositor --features host
cargo build -q -p albox-smoke-tests --bin xdg-client
compositor_bin="$CARGO_TARGET_DIR/debug/albox-compositor"
client_bin="$CARGO_TARGET_DIR/debug/xdg-client"

if [ -n "$parent_socket" ]; then
  [ -S "$parent_socket" ] || { echo "parent Wayland socket missing: $parent_socket" >&2; exit 1; }
  env -u WAYLAND_SOCKET XDG_RUNTIME_DIR="$runtime" WAYLAND_DISPLAY="$parent_socket" \
    "$compositor_bin" >"$compositor_log" 2>&1 &
else
  env -u WAYLAND_SOCKET XDG_RUNTIME_DIR="$runtime" "$compositor_bin" >"$compositor_log" 2>&1 &
fi
compositor_pid=$!

socket="$runtime/albox-compositor-0"
for _ in $(seq 1 200); do
  [ -S "$socket" ] && break
  kill -0 "$compositor_pid" 2>/dev/null || break
  sleep 0.05
done
[ -S "$socket" ] || { echo "compositor socket never appeared" >&2; cat "$compositor_log" >&2; exit 1; }

env -u WAYLAND_SOCKET XDG_RUNTIME_DIR="$runtime" WAYLAND_DISPLAY=albox-compositor-0 \
  "$client_bin" >"$client_log" 2>&1 &
client_pid=$!

for _ in $(seq 1 200); do
  grep -q 'CLIENT_XDG_FRAME_OK' "$client_log" 2>/dev/null && break
  kill -0 "$client_pid" 2>/dev/null || break
  sleep 0.05
done
grep -q 'CLIENT_XDG_FRAME_OK' "$client_log" || {
  echo "client did not complete xdg configure/attach/frame sequence" >&2
  cat "$client_log" >&2
  cat "$compositor_log" >&2
  exit 1
}

python3 - "$compositor_log" <<'PY'
import re
import sys
from pathlib import Path
text = Path(sys.argv[1]).read_text(errors="replace")
for value in re.findall(r"COMPOSITOR_FRAME_RENDERED pixel=([0-9a-f]{8})", text):
    red, green, blue, alpha = (int(value[i:i + 2], 16) for i in (0, 2, 4, 6))
    if (red, green, blue) != (0, 0, 0) and alpha != 0:
        sys.exit(0)
print("no nonblank composited pixel evidence in compositor log", file=sys.stderr)
sys.exit(1)
PY

echo HOST_XDG_OK
