#!/bin/sh
# Builds the self-contained board EGL/xdg client. Set CC to a board-compatible
# cross compiler and SYSROOT/CPPFLAGS/LDFLAGS for the board's wayland/EGL libs.
set -eu
cd "$(dirname "$0")"
: "${CC:=${TARGET_CC:-cc}}"
if [ -n "${SYSROOT:-}" ]; then
    set -- --sysroot="$SYSROOT"
else
    set --
fi
"$CC" "$@" -O2 -Wall -Wextra -o egl-client \
    egl-client.c xdg-shell-protocol.c linux-dmabuf-unstable-v1-protocol.c \
    -lwayland-client -lwayland-egl -lEGL -lGLESv2 \
    ${EXTRA_LDFLAGS:-}
printf 'BOARD_EGL_CLIENT_BUILT cc=%s\n' "$CC"
