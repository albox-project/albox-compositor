#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <wayland-client.h>
#include <wayland-egl.h>
#include <EGL/egl.h>
#include <GLES2/gl2.h>
#include "linux-dmabuf-unstable-v1-client-protocol.h"

#include "xdg-shell-client-protocol.h"

#define FIRST_COLOR "red"
#define SECOND_COLOR "blue"
#define RESTORE_COLOR "green"

struct client {
    struct wl_display *display;
    struct wl_registry *registry;
    struct wl_compositor *compositor;
    struct zwp_linux_dmabuf_v1 *dmabuf;
    uint32_t dmabuf_version;
    struct zwp_linux_dmabuf_feedback_v1 *feedback;
    struct wl_seat *seat;
    struct wl_keyboard *keyboard;
    struct xdg_wm_base *wm_base;
    struct xdg_surface *xdg_surface;
    struct xdg_toplevel *toplevel;
    struct wl_surface *surface;
    struct wl_egl_window *window;
    EGLDisplay egl_display;
    EGLContext egl_context;
    EGLSurface egl_surface;
    int configured;
    int acked;
    int draws;
    int keys;
    int left;
    int armed;
    int post_down[3];
    int post_pair[3];
    int restore_drawn;
    uint32_t configure_serial;
    /* The last size from the compositor, 0 if it sent none. */
    int width;
    int height;
};

static void xdg_wm_base_ping(void *data, struct xdg_wm_base *base, uint32_t serial) {
    (void)data;
    xdg_wm_base_pong(base, serial);
}

static const struct xdg_wm_base_listener wm_base_listener = { xdg_wm_base_ping };

static void xdg_surface_configure(void *data, struct xdg_surface *surface, uint32_t serial) {
    struct client *client = data;
    if (client->acked && serial == client->configure_serial)
        return;
    xdg_surface_ack_configure(surface, serial);
    client->configure_serial = serial;
    client->configured = 1;
    if (!client->acked) {
        client->acked = 1;
        printf("BOARD_EGL_CLIENT_CONFIGURED serial=%u\n", serial);
        fflush(stdout);
    }
}

static const struct xdg_surface_listener xdg_surface_listener = { xdg_surface_configure };

static void xdg_toplevel_configure(void *data, struct xdg_toplevel *toplevel,
                                   int32_t width, int32_t height, struct wl_array *states) {
    struct client *client = data;
    (void)toplevel;
    (void)states;
    client->width = width;
    client->height = height;
}

static void xdg_toplevel_close(void *data, struct xdg_toplevel *toplevel) {
    (void)data;
    (void)toplevel;
    fprintf(stderr, "BOARD_EGL_CLIENT_CLOSE\n");
}

static void xdg_toplevel_configure_bounds(void *data, struct xdg_toplevel *toplevel,
                                          int32_t width, int32_t height) {
    (void)data;
    (void)toplevel;
    (void)width;
    (void)height;
}

static void xdg_toplevel_wm_capabilities(void *data, struct xdg_toplevel *toplevel,
                                         struct wl_array *capabilities) {
    (void)data;
    (void)toplevel;
    (void)capabilities;
}

static const struct xdg_toplevel_listener toplevel_listener = {
    xdg_toplevel_configure, xdg_toplevel_close, xdg_toplevel_configure_bounds,
    xdg_toplevel_wm_capabilities
};

static void keyboard_keymap(void *data, struct wl_keyboard *keyboard, uint32_t format,
                            int32_t fd, uint32_t size) {
    (void)data;
    (void)keyboard;
    (void)format;
    close(fd);
    (void)size;
}

static void keyboard_enter(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                           struct wl_surface *surface, struct wl_array *keys) {
    (void)keyboard;
    (void)serial;
    (void)keys;
    struct client *client = data;
    if (surface == client->surface) {
        printf("BOARD_EGL_CLIENT_FOCUS serial=%u\n", serial);
        if (client->left && !client->armed) {
            client->armed = 1;
            memset(client->post_down, 0, sizeof client->post_down);
            memset(client->post_pair, 0, sizeof client->post_pair);
            printf("BOARD_EGL_CLIENT_POST_REACQUIRE_ARM serial=%u\n", serial);
        }
        fflush(stdout);
    }
}

static void keyboard_leave(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                           struct wl_surface *surface) {
    (void)keyboard;
    struct client *client = data;
    if (surface == client->surface) {
        client->left = 1;
        printf("BOARD_EGL_CLIENT_LEAVE serial=%u\n", serial);
        fflush(stdout);
    }
}

static void keyboard_key(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                         uint32_t time, uint32_t key, uint32_t state) {
    (void)keyboard;
    (void)serial;
    struct client *client = data;
    const char *label = NULL;
    if (key == 103)
        label = "UP";
    else if (key == 28)
        label = "ENTER";
    else if (key == 1)
        label = "ESC";
    if (!label)
        return;
    printf("BOARD_EGL_CLIENT_KEY key=%s code=%u state=%s time=%u\n",
           label, key, state == WL_KEYBOARD_KEY_STATE_PRESSED ? "down" : "up", time);
    fflush(stdout);
    client->keys++;
    if (client->armed) {
        int index = key == 103 ? 0 : key == 28 ? 1 : 2;
        if (state == WL_KEYBOARD_KEY_STATE_PRESSED)
            client->post_down[index] = 1;
        else if (state == WL_KEYBOARD_KEY_STATE_RELEASED && client->post_down[index])
            client->post_pair[index] = 1;
    }
}

static void keyboard_modifiers(void *data, struct wl_keyboard *keyboard, uint32_t serial,
                               uint32_t mods_depressed, uint32_t mods_latched,
                               uint32_t mods_locked, uint32_t group) {
    (void)data;
    (void)keyboard;
    (void)serial;
    (void)mods_depressed;
    (void)mods_latched;
    (void)mods_locked;
    (void)group;
}

static void keyboard_repeat_info(void *data, struct wl_keyboard *keyboard,
                                 int32_t rate, int32_t delay) {
    (void)data;
    (void)keyboard;
    (void)rate;
    (void)delay;
}

static const struct wl_keyboard_listener keyboard_listener = {
    keyboard_keymap, keyboard_enter, keyboard_leave, keyboard_key, keyboard_modifiers,
    keyboard_repeat_info
};

static void frame_done(void *data, struct wl_callback *callback, uint32_t time) {
    (void)data;
    printf("BOARD_EGL_CLIENT_FRAME_CALLBACK time=%u\n", time);
    fflush(stdout);
    wl_callback_destroy(callback);
}

static const struct wl_callback_listener frame_listener = { frame_done };

static void seat_capabilities(void *data, struct wl_seat *seat, uint32_t capabilities) {
    struct client *client = data;
    if ((capabilities & WL_SEAT_CAPABILITY_KEYBOARD) && !client->keyboard) {
        client->keyboard = wl_seat_get_keyboard(seat);
        wl_keyboard_add_listener(client->keyboard, &keyboard_listener, client);
    }
}

static void seat_name(void *data, struct wl_seat *seat, const char *name) {
    (void)data;
    (void)seat;
    (void)name;
}

static const struct wl_seat_listener seat_listener = { seat_capabilities, seat_name };

static void feedback_main_device(void *data, struct zwp_linux_dmabuf_feedback_v1 *feedback,
                                 struct wl_array *device) {
    (void)data;
    (void)feedback;
    uint32_t major = 0, minor = 0;
    if (device->size >= 8) {
        memcpy(&major, device->data, 4);
        memcpy(&minor, (char *)device->data + 4, 4);
    }
    printf("BOARD_EGL_CLIENT_DMABUF_FEEDBACK_MAIN_DEVICE major=%u minor=%u\n", major, minor);
    fflush(stdout);
}

static void feedback_format_table(void *data, struct zwp_linux_dmabuf_feedback_v1 *feedback,
                                  int fd, uint32_t size) {
    (void)data;
    (void)feedback;
    printf("BOARD_EGL_CLIENT_DMABUF_FEEDBACK_FORMAT_TABLE size=%u\n", size);
    close(fd);
    fflush(stdout);
}

static void feedback_done(void *data, struct zwp_linux_dmabuf_feedback_v1 *feedback) {
    (void)data;
    (void)feedback;
    printf("BOARD_EGL_CLIENT_DMABUF_FEEDBACK_DONE\n");
    fflush(stdout);
}

static void feedback_noop(void *data, struct zwp_linux_dmabuf_feedback_v1 *feedback) {
    (void)data;
    (void)feedback;
}

static void feedback_tranche_formats(void *data, struct zwp_linux_dmabuf_feedback_v1 *feedback,
                                     struct wl_array *indices) {
    (void)data;
    (void)feedback;
    (void)indices;
}

static void feedback_tranche_target(void *data, struct zwp_linux_dmabuf_feedback_v1 *feedback,
                                    struct wl_array *device) {
    (void)data;
    (void)feedback;
    (void)device;
}

static void feedback_tranche_flags(void *data, struct zwp_linux_dmabuf_feedback_v1 *feedback,
                                   uint32_t flags) {
    (void)data;
    (void)feedback;
    (void)flags;
}

static const struct zwp_linux_dmabuf_feedback_v1_listener feedback_listener = {
    .main_device = feedback_main_device,
    .format_table = feedback_format_table,
    .done = feedback_done,
    .tranche_done = feedback_noop,
    .tranche_target_device = feedback_tranche_target,
    .tranche_formats = feedback_tranche_formats,
    .tranche_flags = feedback_tranche_flags,
};

static void registry_global(void *data, struct wl_registry *registry, uint32_t id,
                            const char *interface, uint32_t version) {
    struct client *client = data;
    if (!strcmp(interface, "wl_compositor") && version >= 4) {
        client->compositor = wl_registry_bind(registry, id, &wl_compositor_interface, 4);
    } else if (!strcmp(interface, "zwp_linux_dmabuf_v1") && version >= 4) {
        client->dmabuf_version = version;
        client->dmabuf = wl_registry_bind(registry, id, &zwp_linux_dmabuf_v1_interface,
                                          version >= 5 ? 5 : 4);
        printf("BOARD_EGL_CLIENT_DMABUF_GLOBAL advertised=%u bound=%u\n",
               version, version >= 5 ? 5 : 4);
        if (version >= 5) {
            client->feedback = zwp_linux_dmabuf_v1_get_default_feedback(client->dmabuf);
            zwp_linux_dmabuf_feedback_v1_add_listener(client->feedback, &feedback_listener,
                                                      client);
        }
        fflush(stdout);
    } else if (!strcmp(interface, "wl_seat") && version >= 3) {
        client->seat = wl_registry_bind(registry, id, &wl_seat_interface, 3);
        wl_seat_add_listener(client->seat, &seat_listener, client);
    } else if (!strcmp(interface, "xdg_wm_base") && version >= 1) {
        client->wm_base = wl_registry_bind(registry, id, &xdg_wm_base_interface, 1);
        xdg_wm_base_add_listener(client->wm_base, &wm_base_listener, client);
    }
}

static void registry_remove(void *data, struct wl_registry *registry, uint32_t id) {
    (void)data;
    (void)registry;
    (void)id;
}

static const struct wl_registry_listener registry_listener = { registry_global, registry_remove };

static int draw(struct client *client, const char *label, float red, float green, float blue) {
    GLenum error;
    while ((error = glGetError()) != GL_NO_ERROR) {
        fprintf(stderr, "BOARD_EGL_CLIENT_GL_ERROR before=%s error=0x%x\n", label, error);
    }
    glClearColor(red, green, blue, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    error = glGetError();
    if (error != GL_NO_ERROR) {
        fprintf(stderr, "BOARD_EGL_CLIENT_GL_ERROR draw=%s error=0x%x\n", label, error);
        return 0;
    }
    if (eglSwapBuffers(client->egl_display, client->egl_surface) != EGL_TRUE) {
        fprintf(stderr, "BOARD_EGL_CLIENT_SWAP_FAILED draw=%s error=0x%x\n", label, eglGetError());
        return 0;
    }
    client->draws++;
    struct wl_callback *callback = wl_surface_frame(client->surface);
    wl_callback_add_listener(callback, &frame_listener, client);
    wl_surface_commit(client->surface);
    printf("BOARD_EGL_CLIENT_DRAW draw=%d color=%s red=%.2f green=%.2f blue=%.2f\n",
           client->draws, label, red, green, blue);
    fflush(stdout);
    return 1;
}

static int poll_and_flush(struct client *client, int timeout_ms) {
    struct wl_display *display = client->display;
    wl_display_flush(display);
    struct pollfd fd = { .fd = wl_display_get_fd(display), .events = POLLIN };
    int ready = poll(&fd, 1, timeout_ms);
    if (ready < 0) {
        if (errno == EINTR)
            return 0;
        perror("poll");
        return -1;
    }
    if (ready == 0)
        return 0;
    if (wl_display_dispatch(display) < 0) {
        fprintf(stderr, "BOARD_EGL_CLIENT_DISPATCH_FAILED\n");
        return -1;
    }
    return 1;
}

/* A full-screen picture in an alpha format, without an opaque region. The
 * half-transparent band and the area with alpha 0 have a colour, so the picture
 * looks the same only if the compositor ignores alpha on every path. */
static int draw_alpha_frame(struct client *client, int width, int height, int frame) {
    glViewport(0, 0, width, height);
    glDisable(GL_SCISSOR_TEST);
    glClearColor(0.1f, 0.2f, 0.4f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glEnable(GL_SCISSOR_TEST);
    glScissor(0, height / 2, width, height / 8);
    glClearColor(0.5f, 0.25f, 0.0f, 0.5f);
    glClear(GL_COLOR_BUFFER_BIT);
    glScissor(width / 4, height / 8, width / 2, height / 4);
    glClearColor(0.0f, 0.6f, 0.2f, 0.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    /* A moving bar shows tearing and old frames. */
    glScissor((frame * 8) % width, 0, 32, height);
    glClearColor(1.0f, 1.0f, 1.0f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    if (eglSwapBuffers(client->egl_display, client->egl_surface) != EGL_TRUE) {
        fprintf(stderr, "BOARD_EGL_CLIENT_SWAP_FAILED draw=alpha error=0x%x\n", eglGetError());
        return 0;
    }
    return 1;
}

static int run_alpha(struct client *client) {
    int width = client->width, height = client->height;
    for (int frame = 0;; frame++) {
        if (client->width > 0 && client->height > 0
            && (client->width != width || client->height != height)) {
            width = client->width;
            height = client->height;
            wl_egl_window_resize(client->window, width, height, 0, 0);
        }
        if (!draw_alpha_frame(client, width, height, frame) || poll_and_flush(client, 0) < 0)
            return 1;
        if (frame % 500 == 0) {
            printf("BOARD_EGL_CLIENT_ALPHA frame=%d size=%dx%d\n", frame, width, height);
            fflush(stdout);
        }
    }
}

/* The first config with exactly 8 bits for each of red and alpha. */
static int choose_alpha_config(EGLDisplay display, EGLConfig *config) {
    const EGLint attributes[] = {
        EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
        EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
        EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
        EGL_NONE,
    };
    EGLConfig configs[64];
    EGLint count = 0;
    if (!eglChooseConfig(display, attributes, configs, 64, &count))
        return 0;
    for (EGLint i = 0; i < count; i++) {
        EGLint red = 0, alpha = 0;
        eglGetConfigAttrib(display, configs[i], EGL_RED_SIZE, &red);
        eglGetConfigAttrib(display, configs[i], EGL_ALPHA_SIZE, &alpha);
        if (red == 8 && alpha == 8) {
            *config = configs[i];
            return 1;
        }
    }
    return 0;
}

int main(int argc, char **argv) {
    struct client client = { 0 };
    int alpha = argc > 1 && !strcmp(argv[1], "--alpha");
    if (argc > 1 && !alpha) {
        fprintf(stderr, "usage: %s [--alpha]\n", argv[0]);
        return 2;
    }
    const char *socket = getenv("WAYLAND_SOCKET");
    int fd = -1;
    if (socket) {
        fd = atoi(socket);
        if (fcntl(fd, F_GETFD) < 0) {
            perror("WAYLAND_SOCKET fd");
            return 1;
        }
        client.display = wl_display_connect_to_fd(fd);
    } else {
        client.display = wl_display_connect(NULL);
    }
    if (!client.display) {
        fprintf(stderr, "BOARD_EGL_CLIENT_CONNECT_FAILED\n");
        return 1;
    }
    client.registry = wl_display_get_registry(client.display);
    wl_registry_add_listener(client.registry, &registry_listener, &client);
    wl_display_roundtrip(client.display);
    if (!client.compositor || !client.wm_base || !client.seat) {
        fprintf(stderr, "BOARD_EGL_CLIENT_MISSING_GLOBALS compositor=%d wm_base=%d seat=%d\n",
                client.compositor != NULL, client.wm_base != NULL, client.seat != NULL);
        return 1;
    }
    client.surface = wl_compositor_create_surface(client.compositor);
    client.xdg_surface = xdg_wm_base_get_xdg_surface(client.wm_base, client.surface);
    xdg_surface_add_listener(client.xdg_surface, &xdg_surface_listener, &client);
    client.toplevel = xdg_surface_get_toplevel(client.xdg_surface);
    xdg_toplevel_add_listener(client.toplevel, &toplevel_listener, &client);
    xdg_toplevel_set_title(client.toplevel, "albox-drm-egl-test");
    if (!alpha)
        xdg_surface_set_window_geometry(client.xdg_surface, 0, 0, 256, 144);
    wl_surface_commit(client.surface);
    while (!client.configured) {
        if (poll_and_flush(&client, 2000) < 0)
            return 1;
    }
    wl_display_roundtrip(client.display);

    if (alpha && (client.width <= 0 || client.height <= 0)) {
        fprintf(stderr, "BOARD_EGL_CLIENT_NO_CONFIGURE_SIZE\n");
        return 1;
    }
    client.window = wl_egl_window_create(client.surface, alpha ? client.width : 256,
                                         alpha ? client.height : 144);
    if (!client.window) {
        fprintf(stderr, "BOARD_EGL_CLIENT_NO_WINDOW\n");
        return 1;
    }
    client.egl_display = eglGetDisplay((EGLNativeDisplayType)client.display);
    if (client.egl_display == EGL_NO_DISPLAY || !eglInitialize(client.egl_display, NULL, NULL)) {
        fprintf(stderr, "BOARD_EGL_CLIENT_EGL_INIT_FAILED error=0x%x\n", eglGetError());
        return 1;
    }
    eglBindAPI(EGL_OPENGL_ES_API);
    EGLConfig config;
    EGLint count = 0;
    const EGLint attributes[] = {
        EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
        EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
        EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8,
        EGL_NONE,
    };
    int found = alpha
        ? choose_alpha_config(client.egl_display, &config)
        : eglChooseConfig(client.egl_display, attributes, &config, 1, &count) && count > 0;
    if (!found) {
        fprintf(stderr, "BOARD_EGL_CLIENT_NO_CONFIG\n");
        return 1;
    }
    const EGLint context_attributes[] = { EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE };
    client.egl_context = eglCreateContext(client.egl_display, config, EGL_NO_CONTEXT,
                                          context_attributes);
    client.egl_surface = eglCreateWindowSurface(client.egl_display, config,
                                                (EGLNativeWindowType)client.window, NULL);
    if (client.egl_context == EGL_NO_CONTEXT || client.egl_surface == EGL_NO_SURFACE
        || eglMakeCurrent(client.egl_display, client.egl_surface, client.egl_surface,
                          client.egl_context) != EGL_TRUE) {
        fprintf(stderr, "BOARD_EGL_CLIENT_SURFACE_FAILED error=0x%x\n", eglGetError());
        return 1;
    }
    const char *renderer = (const char *)glGetString(GL_RENDERER);
    printf("BOARD_EGL_CLIENT_READY renderer=%s\n", renderer ? renderer : "(null)");
    fflush(stdout);
    if (!renderer || strstr(renderer, "softpipe") || strstr(renderer, "llvmpipe") ||
        strstr(renderer, "swrast") || strstr(renderer, "zink")) {
        fprintf(stderr, "BOARD_EGL_CLIENT_SOFTWARE_RENDERER renderer=%s\n",
                renderer ? renderer : "(null)");
        return 1;
    }
    if (!strstr(renderer, "Panfrost") && !strstr(renderer, "Mali") &&
        !strstr(renderer, "panfrost")) {
        fprintf(stderr, "BOARD_EGL_CLIENT_UNVERIFIED_RENDERER renderer=%s\n", renderer);
        return 1;
    }

    if (alpha)
        return run_alpha(&client);

    if (!draw(&client, FIRST_COLOR, 0.9f, 0.05f, 0.1f))
        return 1;
    if (poll_and_flush(&client, 1000) < 0)
        return 1;
    if (!draw(&client, SECOND_COLOR, 0.05f, 0.2f, 0.95f))
        return 1;
    printf("BOARD_EGL_CLIENT_TWO_DRAWS_OK\n");
    fflush(stdout);

    while (1) {
        int result = poll_and_flush(&client, 250);
        if (result < 0)
            return 1;
        int pairs = client.post_pair[0] && client.post_pair[1] && client.post_pair[2];
        if (client.armed && pairs && !client.restore_drawn) {
            printf("BOARD_EGL_CLIENT_POST_REACQUIRE_KEYS_OK\n");
            fflush(stdout);
            client.restore_drawn = draw(&client, RESTORE_COLOR, 0.05f, 0.75f, 0.15f);
            if (!client.restore_drawn)
                return 1;
            printf("BOARD_EGL_CLIENT_KEYS_AND_RESTORE_READY draws=%d\n", client.draws);
            fflush(stdout);
        }
    }
}
