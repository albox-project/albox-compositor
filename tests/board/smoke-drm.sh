#!/bin/sh
# Board proof for T723. Never prints BOARD_DRM_FRAME_OK unless every real-board
# condition below is observed. Run from the solovox-z8pro serial console with
# SGC stopped. chvt is performed by the operator from serial, in two steps.
set -eu

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"
BOARD_DIR="$ROOT/tests/board"

fail() {
    printf 'BOARD_DRM_FAIL reason=%s\n' "$1" >&2
    exit 1
}

revoke_unavailable() {
    printf 'BOARD_SEAT_REVOKE_UNAVAILABLE reason=%s\n' "$1" >&2
    exit 1
}

wait_log() {
    pattern=$1
    limit=$2
    count=0
    while [ "$count" -lt "$limit" ]; do
        if grep -q "$pattern" "$BOARD_LOG"; then
            return 0
        fi
        sleep 0.1
        count=$((count + 1))
    done
    return 1
}

last_id() {
    grep "$1" "$BOARD_LOG" | sed -n 's/.*id=\([0-9][0-9]*\).*/\1/p' | tail -1
}

[ -r /proc/version ] || fail 'not-a-linux-board'
case "$(uname -m)" in
    aarch64|armv7l|armv8l) ;;
    *) fail 'not-aarch64-board' ;;
esac

command -v chvt >/dev/null 2>&1 || revoke_unavailable 'no-chvt'
[ -e /dev/dri/card0 ] || fail 'no-dri-card0'
[ -e /dev/dri/renderD128 ] || fail 'no-renderD128'
for library in libEGL.so libGLESv2.so libgbm.so libinput.so libseat.so; do
    found=0
    for directory in /usr/lib /usr/lib64 /lib /lib64; do
        [ -e "$directory/$library" ] && found=1
    done
    [ "$found" = 1 ] || fail "runtime-library-missing:$library"
done

IR_DEVICE=
for dev in /dev/input/event*; do
    [ -e "$dev" ] || continue
    name_file="/sys/class/input/$(basename "$dev")/device/name"
    name=$(cat "$name_file" 2>/dev/null || printf '')
    case "$name" in
        *sunxi-ir*|*rc-core*|*rc_core*) IR_DEVICE="$dev" ;;
    esac
done
[ -n "$IR_DEVICE" ] || fail 'no-rc-core-remote-device'
printf 'BOARD_IR_DEVICE path=%s name=%s\n' "$IR_DEVICE" "$(cat "/sys/class/input/$(basename "$IR_DEVICE")/device/name")"

for node in /run/seatd.sock /run/albox-xdg; do
    [ -e "$node" ] || printf 'BOARD_PREFLIGHT_NOTE missing=%s\n' "$node"
done

[ -x "$BOARD_DIR/egl-client" ] || fail 'no-prebuilt-egl-client-build-it-with-build-egl-client.sh'

BIN=${ALBOX_COMPOSITOR_BIN:-target/aarch64-unknown-linux-gnu/release/albox-compositor}
[ -x "$BIN" ] || fail "no-board-binary:$BIN"

BOARD_LOG=${BOARD_LOG:-/tmp/agentboard/scratch/t723-board.log}
mkdir -p "$(dirname "$BOARD_LOG")"
: > "$BOARD_LOG"
RUNTIME_DIR=${XDG_RUNTIME_DIR:-/run/albox-xdg}
mkdir -p "$RUNTIME_DIR"
chmod 700 "$RUNTIME_DIR"

ALBOX_BOARD_CLIENT="$BOARD_DIR/egl-client" \
    XDG_RUNTIME_DIR="$RUNTIME_DIR" \
    "$BIN" > "$BOARD_LOG" 2>&1 &
PID=$!
cleanup() {
    kill "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

wait_log 'BOARD_DRM_PLANE' 120 || fail 'no-primary-plane-log'
grep -q 'BOARD_DRM_EGL_FORMATS' "$BOARD_LOG" || fail 'no-egl-format-log'
grep -q 'BOARD_DRM_FORMAT_CANDIDATES' "$BOARD_LOG" || fail 'no-scanout-candidates'
grep -q 'BOARD_DRM_FORMAT_SELECTED' "$BOARD_LOG" || fail 'no-selected-scanout-format'
wait_log 'BOARD_DRM_VBLANK_NOTIFIER' 120 || fail 'no-vblank-notifier'
wait_log 'BOARD_CLIENT_TRUSTED' 120 || fail 'no-trusted-client'
wait_log 'BOARD_EGL_CLIENT_CONFIGURED' 120 || fail 'no-xdg-configure-ack'
wait_log 'BOARD_EGL_CLIENT_DMABUF_GLOBAL' 120 || fail 'no-dmabuf-global'
wait_log 'BOARD_EGL_CLIENT_DMABUF_FEEDBACK_DONE' 120 || fail 'no-dmabuf-feedback'
wait_log 'BOARD_DRM_GPU_DEVICE display_card=' 120 || fail 'no-gpu-render-node-feedback'
grep -q 'BOARD_DMABUF_FEEDBACK device=/dev/dri/renderD128' "$BOARD_LOG" ||
    fail 'feedback-not-render-node'
grep -q 'BOARD_EGL_CLIENT_READY renderer=' "$BOARD_LOG" || fail 'no-egl-client-ready'
if grep -q 'BOARD_EGL_CLIENT_SOFTWARE_RENDERER\|BOARD_EGL_CLIENT_UNVERIFIED_RENDERER' "$BOARD_LOG"; then
    fail 'hardware-gl-required'
fi
grep -q 'renderer=.*Panfrost\|renderer=.*Mali\|renderer=.*panfrost' "$BOARD_LOG" ||
    fail 'no-verified-hardware-renderer'
wait_log 'BOARD_EGL_CLIENT_DRAW draw=1 color=red' 150 || fail 'no-first-red-gl-draw'
wait_log 'BOARD_DMABUF_IMPORT_ACCEPTED' 150 || fail 'no-client-dmabuf-import'
FIRST_ID=$(last_id 'BOARD_DRM_FLIP_QUEUED kind=CLIENT_CONTENT')
wait_log "BOARD_DRM_FLIP_COMPLETE id=$FIRST_ID kind=CLIENT_CONTENT" 150 ||
    fail 'no-first-client-content-flip-complete'
wait_log 'BOARD_EGL_CLIENT_DRAW draw=2 color=blue' 150 || fail 'no-second-blue-gl-draw'
SECOND_ID=$(last_id 'BOARD_DRM_FLIP_QUEUED kind=CLIENT_CONTENT')
[ "$SECOND_ID" -gt "$FIRST_ID" ] || fail 'content-flip-ids-not-increasing'
wait_log "BOARD_DRM_FLIP_COMPLETE id=$SECOND_ID kind=CLIENT_CONTENT" 150 ||
    fail 'no-second-client-content-flip-complete'
wait_log 'BOARD_EGL_CLIENT_TWO_DRAWS_OK' 60 || fail 'no-two-draws-confirmation'

printf 'BOARD_DRM_FRAMES_READY first_flip=%s second_flip=%s log=%s\n' \
    "$FIRST_ID" "$SECOND_ID" "$BOARD_LOG"
printf 'BOARD_OPERATOR_STEP operator: confirm red then blue on HDMI, then press serial: chvt 2\n'
if [ "${BOARD_OPERATOR_AUTOMATE_VT:-0}" != 1 ]; then
    printf 'BOARD_OPERATOR_CHVT_2_READY> '
    read -r acknowledgement
    [ "$acknowledgement" = "chvt 2" ] || fail 'operator-chvt2-not-acknowledged'
fi
chvt 2 || revoke_unavailable 'chvt2-failed'
wait_log 'BOARD_SEAT_PAUSE' 150 || revoke_unavailable 'no-pause-event'
grep -q 'BOARD_DRM_TEARDOWN' "$BOARD_LOG" || revoke_unavailable 'no-drm-master-release'
printf 'BOARD_OPERATOR_STEP operator: press serial: chvt 1\n'
if [ "${BOARD_OPERATOR_AUTOMATE_VT:-0}" != 1 ]; then
    printf 'BOARD_OPERATOR_CHVT_1_READY> '
    read -r acknowledgement
    [ "$acknowledgement" = "chvt 1" ] || fail 'operator-chvt1-not-acknowledged'
fi
chvt 1 || revoke_unavailable 'chvt1-failed'
wait_log 'BOARD_SEAT_ACTIVATE' 150 || revoke_unavailable 'no-activate-event'
wait_log 'BOARD_SEAT_REACQUIRE' 150 || fail 'no-drm-master-reacquire'
wait_log 'BOARD_DRM_VBLANK_NOTIFIER registered generation=2' 150 || fail 'no-new-vblank-notifier'
grep -q 'BOARD_DMABUF_FEEDBACK device=/dev/dri/renderD128' "$BOARD_LOG" ||
    fail 'gpu-feedback-not-rebound'

# Everything below is judged only on log lines AFTER the ordered
# ACTIVATE -> REACQUIRE -> new notifier -> client POST_REACQUIRE_ARM boundary.
wait_log 'BOARD_EGL_CLIENT_POST_REACQUIRE_ARM' 300 || fail 'no-client-post-reacquire-arm'
ACT_LINE=$(grep -n 'BOARD_SEAT_ACTIVATE' "$BOARD_LOG" | tail -1 | cut -d: -f1)
REA_LINE=$(grep -n 'BOARD_SEAT_REACQUIRE' "$BOARD_LOG" | tail -1 | cut -d: -f1)
NOT_LINE=$(grep -n 'BOARD_DRM_VBLANK_NOTIFIER registered generation=2' "$BOARD_LOG" | tail -1 | cut -d: -f1)
ARM_LINE=$(grep -n 'BOARD_EGL_CLIENT_POST_REACQUIRE_ARM' "$BOARD_LOG" | tail -1 | cut -d: -f1)
[ "$ACT_LINE" -lt "$REA_LINE" ] && [ "$REA_LINE" -lt "$NOT_LINE" ] && [ "$NOT_LINE" -lt "$ARM_LINE" ] ||
    fail 'post-restore-boundary-out-of-order'
printf 'BOARD_OPERATOR_STEP operator: press physical remote UP, ENTER, ESC (each press and release) now\n'
wait_log 'BOARD_EGL_CLIENT_POST_REACQUIRE_KEYS_OK' 600 || fail 'no-post-reacquire-client-key-pairs'
AFTER=$(sed -n "$((ARM_LINE + 1)),\$p" "$BOARD_LOG")
for code in UP ENTER ESC; do
    first_down=$(printf '%s\n' "$AFTER" | grep -n "BOARD_EGL_CLIENT_KEY key=$code .* state=down" | sed -n '1p' | cut -d: -f1)
    last_up=$(printf '%s\n' "$AFTER" | grep -n "BOARD_EGL_CLIENT_KEY key=$code .* state=up" | tail -1 | cut -d: -f1)
    [ -n "$first_down" ] && [ -n "$last_up" ] && [ "$first_down" -lt "$last_up" ] ||
        fail "missing-post-arm-key-pair:$code"
done
wait_log 'BOARD_EGL_CLIENT_KEYS_AND_RESTORE_READY' 150 || fail 'no-restore-ready'
wait_log 'BOARD_EGL_CLIENT_DRAW draw=3 color=green' 150 || fail 'no-post-restore-green-draw'
RESTORE_ID=$(last_id 'BOARD_DRM_FLIP_QUEUED kind=CLIENT_CONTENT')
wait_log "BOARD_DRM_FLIP_COMPLETE id=$RESTORE_ID kind=CLIENT_CONTENT" 150 ||
    fail 'no-post-restore-client-content-flip-complete'
[ "$RESTORE_ID" -gt "$SECOND_ID" ] || fail 'post-restore-flip-id-not-fresh'
grep -q "BOARD_DRM_FLIP_COMPLETE id=$SECOND_ID kind=CLIENT_CONTENT" "$BOARD_LOG" ||
    fail 'original-flip-evidence-lost'

printf 'BOARD_OPERATOR_STEP operator: type exactly: confirmed red blue green flip=%s\n' "$RESTORE_ID"
if [ "${BOARD_OPERATOR_AUTOMATE_VISUAL:-0}" != 1 ]; then
    printf 'BOARD_OPERATOR_VISUAL_CONFIRM> '
    read -r confirmation
    [ "$confirmation" = "confirmed red blue green flip=$RESTORE_ID" ] ||
        fail 'operator-visual-confirmation-mismatch'
    printf 'BOARD_VISUAL_CONFIRMATION operator=interactive flip=%s\n' "$RESTORE_ID"
else
    fail 'interactive-visual-confirmation-required'
fi

kill -0 "$PID" 2>/dev/null || fail 'compositor-exited-before-marker'
printf 'BOARD_DRM_FRAME_OK log=%s flips=%s,%s,%s remote_keys=post-arm-3-pairs visual=confirmed\n' \
    "$BOARD_LOG" "$FIRST_ID" "$SECOND_ID" "$RESTORE_ID"
