#!/bin/sh
set -eu

if [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
    echo "DISPLAY or WAYLAND_DISPLAY must be set" >&2
    exit 1
fi

CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
export CARGO_TARGET_DIR

runtime="$(mktemp -d "${TMPDIR:-/tmp}/albox-smoke-host.XXXXXX")"
chmod 700 "$runtime"
compositor_log="$runtime/compositor.log"
client_log="$runtime/client.log"
compositor_pid=""
client_pid=""

cleanup() {
    if [ -n "$client_pid" ]; then
        kill "$client_pid" 2>/dev/null || true
        wait "$client_pid" 2>/dev/null || true
    fi
    if [ -n "$compositor_pid" ]; then
        kill "$compositor_pid" 2>/dev/null || true
        wait "$compositor_pid" 2>/dev/null || true
    fi
    rm -rf "$runtime"
}
trap cleanup EXIT

if [ -n "${DISPLAY:-}" ]; then
    parent_env="env -u WAYLAND_DISPLAY"
else
    case "$WAYLAND_DISPLAY" in
        /*) parent_socket="$WAYLAND_DISPLAY" ;;
        *) parent_socket="${XDG_RUNTIME_DIR:-$runtime}/$WAYLAND_DISPLAY" ;;
    esac
    if [ ! -S "$parent_socket" ]; then
        echo "WAYLAND_DISPLAY socket missing: $parent_socket" >&2
        exit 1
    fi
    parent_env="env WAYLAND_DISPLAY=$parent_socket"
fi

cat >"$runtime/compositor.toml" <<EOF
[control]
bus = "$runtime/ipc-broker.sock"
broker_uid = $(id -u)
EOF

cargo build -q --locked -p albox-compositor --features host
cargo build -q --locked -p albox-smoke-tests --bin create-client-run
cargo build -q --locked -p albox-smoke-tests --bin xdg-client

compositor_bin="$CARGO_TARGET_DIR/debug/albox-compositor"
create_client_run_bin="$CARGO_TARGET_DIR/debug/create-client-run"
client_bin="$CARGO_TARGET_DIR/debug/xdg-client"

$parent_env \
    XDG_RUNTIME_DIR="$runtime" \
    ALBOX_COMPOSITOR_CONFIG="$runtime/compositor.toml" \
    env -u WAYLAND_SOCKET \
    "$compositor_bin" >"$compositor_log" 2>&1 &
compositor_pid=$!

i=0
while ! grep -q "MANAGED_MODE public_socket=off" "$compositor_log" 2>/dev/null; do
    if ! kill -0 "$compositor_pid" 2>/dev/null; then
        cat "$compositor_log" >&2
        exit 1
    fi
    i=$((i + 1))
    if [ "$i" -ge 100 ]; then
        echo "timed out waiting for compositor MANAGED_MODE" >&2
        cat "$compositor_log" >&2
        exit 1
    fi
    sleep 0.1
done

if [ -e "$runtime/control.sock" ]; then
    echo "unexpected control.sock in $runtime" >&2
    exit 1
fi

"$create_client_run_bin" --in-process-broker --bus "$runtime/ipc-broker.sock" --label smoke --kind app -- "$client_bin" >"$client_log" 2>&1 &
client_pid=$!

i=0
while ! grep -q "CLIENT_XDG_FRAME_OK" "$client_log" 2>/dev/null; do
    if ! kill -0 "$client_pid" 2>/dev/null; then
        cat "$client_log" >&2
        cat "$compositor_log" >&2
        exit 1
    fi
    i=$((i + 1))
    if [ "$i" -ge 100 ]; then
        echo "timed out waiting for CLIENT_XDG_FRAME_OK" >&2
        cat "$client_log" >&2
        cat "$compositor_log" >&2
        exit 1
    fi
    sleep 0.1
done

grep -q "CONTROL_CREATE_CLIENT label=smoke kind=app" "$compositor_log"
python3 - "$compositor_log" <<'PY'
import re, sys
text = open(sys.argv[1]).read()
matches = re.findall(r"COMPOSITOR_FRAME_RENDERED pixel=([0-9a-fA-F]{8})", text)
if not matches or all(p == "00000000" for p in matches):
    sys.stderr.write(f"no nonblank COMPOSITOR_FRAME_RENDERED pixel in {sys.argv[1]}\n")
    sys.exit(1)
PY

echo "HOST_XDG_OK"
