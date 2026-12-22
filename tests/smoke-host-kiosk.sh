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

start_compositor() {
  # $1 runtime dir, $2 config path, $3 log. No launcher/trust env overrides.
  mkdir -p "$1"; chmod 700 "$1"
  env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET -u ALBOX_LAUNCHER -u ALBOX_KIOSK_LAUNCHER \
    -u ALBOX_BOARD_CLIENT -u ALBOX_TRUST_FIRST_CLIENT -u ALBOX_LAUNCHER_ARGS \
    XDG_RUNTIME_DIR="$1" ALBOX_COMPOSITOR_CONFIG="$2" \
    ALBOX_HOST_KEY_FD=9 ALBOX_HEADLESS_HOST=1 "$compositor_bin" >"$3" 2>&1 &
  compositor_pid=$!
  for _ in $(seq 1 200); do
    [ -S "$1/albox-compositor-0" ] && return 0
    kill -0 "$compositor_pid" 2>/dev/null || break
    sleep 0.05
  done
  echo "compositor socket never appeared" >&2; cat "$3" >&2; exit 1
}

# Explicit missing / invalid config is fatal: marker on stderr, exit 3, no socket, no app.
for case in missing invalid; do
  rt="$runtime/$case"; log="$runtime/$case.log"; cfg="$runtime/$case.toml"
  mkdir -p "$rt"; chmod 700 "$rt"
  [ "$case" = invalid ] && printf 'this is [not toml\n' >"$cfg"
  want=CONFIG_MISSING; [ "$case" = invalid ] && want=CONFIG_INVALID
  status=0
  env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET -u ALBOX_LAUNCHER -u ALBOX_KIOSK_LAUNCHER \
    -u ALBOX_BOARD_CLIENT -u ALBOX_LAUNCHER_ARGS \
    XDG_RUNTIME_DIR="$rt" ALBOX_COMPOSITOR_CONFIG="$cfg" ALBOX_HEADLESS_HOST=1 \
    "$compositor_bin" >"$log" 2>&1 || status=$?
  [ "$status" = 3 ] || { echo "$case config: exit $status, want 3" >&2; cat "$log" >&2; exit 1; }
  grep -q "$want path=$cfg" "$log" || { echo "no $want line" >&2; cat "$log" >&2; exit 1; }
  if [ -e "$rt/albox-compositor-0" ] || grep -q 'LAUNCHER_SPAWNED' "$log"; then
    echo "$case config: socket or app started" >&2; cat "$log" >&2; exit 1
  fi
done

# No ALBOX_COMPOSITOR_CONFIG and no default file: optional, runs app-less and never
# trusts a public client.
rt="$runtime/default-missing"; log="$runtime/default-missing.log"; clog="$runtime/default-missing-client.log"
mkdir -p "$rt"; chmod 700 "$rt"
env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET -u ALBOX_LAUNCHER -u ALBOX_KIOSK_LAUNCHER \
  -u ALBOX_BOARD_CLIENT -u ALBOX_TRUST_FIRST_CLIENT -u ALBOX_LAUNCHER_ARGS -u ALBOX_COMPOSITOR_CONFIG \
  XDG_RUNTIME_DIR="$rt" ALBOX_HOST_KEY_FD=9 ALBOX_HEADLESS_HOST=1 "$compositor_bin" >"$log" 2>&1 &
compositor_pid=$!
for _ in $(seq 1 200); do
  [ -S "$rt/albox-compositor-0" ] && break
  kill -0 "$compositor_pid" 2>/dev/null || break
  sleep 0.05
done
[ -S "$rt/albox-compositor-0" ] || { echo "default-missing: no socket" >&2; cat "$log" >&2; exit 1; }
env -u WAYLAND_SOCKET XDG_RUNTIME_DIR="$rt" WAYLAND_DISPLAY=albox-compositor-0 \
  "$launcher_bin" >"$clog" 2>&1 &
public_pid=$!
sleep 1
kill "$public_pid" 2>/dev/null || true; wait "$public_pid" 2>/dev/null || true
grep -q 'CONFIG_MISSING path=/etc/albox-compositor/compositor.toml' "$log" || { echo "no default CONFIG_MISSING" >&2; cat "$log" >&2; exit 1; }
if grep -q 'LAUNCHER_SPAWNED' "$log" || grep -q 'CLIENT_KEYBOARD_ENTER' "$clog" || grep -q 'pixel=00ff40ff' "$log"; then
  echo "default-missing: public client trusted or app started" >&2; cat "$log" "$clog" >&2; exit 1
fi
reap "$compositor_pid"; compositor_pid=""

# Managed apps named by the config only: entry 0 is the kiosk, entry 1 a long-running
# helper, entry 2 a helper that cannot spawn and must never be retried.
helper="$runtime/helper.sh"
printf '#!/bin/sh\nexec sleep 600\n' >"$helper"
chmod 700 "$helper"
cat >"$runtime/compositor.toml" <<EOF
[[apps]]
command = "$launcher_bin"
restart = "always"

[[apps]]
command = "$helper"
restart = "always"

[[apps]]
command = "$runtime/missing-helper"
restart = "never"
EOF
start_compositor "$runtime" "$runtime/compositor.toml" "$compositor_log"

wait_for_marker "$compositor_log" 'CLIENT_CONFIGURED' 200 || {
  echo "launcher did not receive xdg configure" >&2
  cat "$compositor_log" >&2; exit 1
}

wait_for_marker "$compositor_log" 'CLIENT_KEYBOARD_ENTER' 200 || {
  echo "launcher never observed a keyboard enter" >&2
  cat "$compositor_log" >&2; exit 1
}
send_key 102 1
wait_for_marker "$compositor_log" 'CLIENT_KEY_PRESSED 102' 200 || {
  echo "HOME did not reach the focused launcher" >&2
  cat "$compositor_log" >&2; exit 1
}
send_key 102 0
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
grep -q 'CLIENT_KEYBOARD_ENTER' "$compositor_log" || { echo "no client-observed keyboard enter" >&2; exit 1; }
grep -q 'COMPOSITOR_FRAME_RENDERED pixel=00ff40ff' "$compositor_log" || {
  echo "compositor did not render trusted launcher pixel" >&2
  cat "$compositor_log" >&2; exit 1
}

# Launcher exit clears focus; no fallback client is rendered or focused.
spawn_pid() {
  sed -n 's/.*LAUNCHER_SPAWNED pid=\([0-9][0-9]*\).*/\1/p' "$compositor_log" | sed -n "$1p"
}
wait_spawn() {
  for _ in $(seq 1 200); do
    [ "$(grep -c 'LAUNCHER_SPAWNED' "$compositor_log")" -ge "$1" ] && return 0
    sleep 0.05
  done
  echo "launcher spawn #$1 never happened" >&2; cat "$compositor_log" >&2; exit 1
}
wait_enters() {
  for _ in $(seq 1 200); do
    [ "$(grep -c 'CLIENT_KEYBOARD_ENTER' "$compositor_log")" -ge "$1" ] && return 0
    sleep 0.05
  done
  echo "fewer than $1 keyboard enters" >&2; cat "$compositor_log" >&2; exit 1
}

# The first launcher exits by itself after its checks; the supervisor respawns it.
first_pid=$(spawn_pid 1)
case "$first_pid" in ''|*[!0-9]*) echo "no launcher pid" >&2; exit 1 ;; esac
wait_spawn 2
second_pid=$(spawn_pid 2)
[ "$second_pid" != "$first_pid" ] || { echo "respawn reused pid" >&2; exit 1; }
wait_enters 2
# Kill the respawned (still waiting) launcher; a public client connecting inside the
# restart delay must stay untrusted while the supervisor starts a third launcher.
kill "$second_pid" 2>/dev/null || true
env -u WAYLAND_SOCKET XDG_RUNTIME_DIR="$runtime" WAYLAND_DISPLAY=albox-compositor-0 \
  "$launcher_bin" >"$restart_log" 2>&1 &
restart_pid=$!
wait_for_marker "$compositor_log" 'LAUNCHER_CLEARED focus=false' 100 || {
  echo "compositor did not clear launcher trust/focus on exit" >&2
  cat "$compositor_log" >&2; exit 1
}
wait_spawn 3
third_pid=$(spawn_pid 3)
case "$third_pid" in ''|"$first_pid"|"$second_pid") echo "no distinct third pid" >&2; exit 1 ;; esac
[ "$(grep -c 'LAUNCHER_SPAWNED' "$compositor_log")" -eq 3 ] || { echo "parallel launchers" >&2; exit 1; }
wait_enters 3
presses_before=$(grep -c 'CLIENT_KEY_PRESSED 103' "$compositor_log" || true)
for code in 103 28 1; do
  send_key "$code" 1
  sleep 0.08
  send_key "$code" 0
  sleep 0.08
done
sleep 0.3
[ "$(grep -c 'CLIENT_KEY_PRESSED 103' "$compositor_log")" -gt "$presses_before" ] || {
  echo "respawned launcher missed keys" >&2; cat "$compositor_log" >&2; exit 1
}
# The public client stayed untrusted: never focused, never sent keys.
if grep -q 'CLIENT_KEYBOARD_ENTER\|CLIENT_KEY_PRESSED' "$restart_log"; then
  echo "public client was focused during restart" >&2; cat "$restart_log" >&2; exit 1
fi

# Fullscreen kiosk sizing: the client followed the 640x360 output configure and
# committed a buffer of exactly that size, for both launches.
for log in "$compositor_log"; do
  for marker in 'CLIENT_FULLSCREEN_SIZE width=640 height=360' 'CLIENT_BUFFER_COMMITTED width=640 height=360'; do
    grep -q "$marker" "$log" || {
      echo "missing '$marker' in $log" >&2
      cat "$log" >&2; exit 1
    }
  done
done

# Helper isolation: the long-running helper kept its pid through the kiosk kill and
# respawn, the unspawnable one failed exactly once, and neither was ever restarted.
helper_pid=$(sed -n 's/.*APP_SPAWNED index=1 .* pid=\([0-9][0-9]*\).*/\1/p' "$compositor_log")
case "$helper_pid" in ''|*[!0-9]*) echo "helper pid not unique/missing" >&2; cat "$compositor_log" >&2; exit 1 ;; esac
kill -0 "$helper_pid" 2>/dev/null || { echo "helper died with the kiosk" >&2; exit 1; }
[ "$(grep -c 'APP_SPAWN_FAILED index=2 ' "$compositor_log")" -eq 1 ] || {
  echo "failing never helper not logged exactly once" >&2; cat "$compositor_log" >&2; exit 1
}
if grep -q 'APP_RESTART_IN index=[12] ' "$compositor_log"; then
  echo "helper restarted unexpectedly" >&2; cat "$compositor_log" >&2; exit 1
fi

echo KIOSK_FOCUS_OK
