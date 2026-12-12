#!/usr/bin/env bash
set -u

cd "$(dirname "$0")/.." || exit 1
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"

if [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
  echo "no parent display (DISPLAY or WAYLAND_DISPLAY); host smoke not run" >&2
  exit 1
fi

runtime=$(mktemp -d "${TMPDIR:-/tmp}/albox-smoke.XXXXXX") || exit 1
chmod 700 "$runtime" || exit 1
compositor_log="$runtime/compositor.log"
client_log="$runtime/client.log"
compositor_pid=""
client_pid=""

cleanup() {
  [ -n "$client_pid" ] && kill "$client_pid" 2>/dev/null
  [ -n "$compositor_pid" ] && kill "$compositor_pid" 2>/dev/null
  wait "$client_pid" 2>/dev/null
  wait "$compositor_pid" 2>/dev/null
  rm -rf "$runtime"
}
trap cleanup EXIT

unset WAYLAND_DISPLAY
XDG_RUNTIME_DIR="$runtime" cargo run -q -p albox-compositor --features host >"$compositor_log" 2>&1 &
compositor_pid=$!

socket="$runtime/albox-compositor-0"
for _ in $(seq 1 100); do
  [ -S "$socket" ] && break
  kill -0 "$compositor_pid" 2>/dev/null || break
  sleep 0.05
done
[ -S "$socket" ] || { echo "compositor socket never appeared" >&2; cat "$compositor_log" >&2; exit 1; }

XDG_RUNTIME_DIR="$runtime" WAYLAND_DISPLAY=albox-compositor-0 \
  cargo run -q -p albox-smoke-tests --bin xdg-client >"$client_log" 2>&1 &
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

# The compositor must actually composite the nonblank shm buffer onto the nested output.
python3 - "$compositor_log" <<'PY'
import sys
from pathlib import Path
log = Path(sys.argv[1]).read_text(errors="replace")
if "COMPOSITOR_FRAME_RENDERED pixel=0040ff" not in log:
    print("no nonblank composited pixel evidence in compositor log", file=sys.stderr)
    sys.exit(1)
PY

echo HOST_XDG_OK
