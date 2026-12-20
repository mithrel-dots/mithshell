#define _GNU_SOURCE
/* Sample each nested output repaint without starting a new grim process. */
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>
#include "wlr-screencopy.h"

static struct wl_shm *shm;
static struct wl_output *output;
static const char *output_name;
static struct zwlr_screencopy_manager_v1 *manager;
static struct wl_buffer *buffer;
static uint32_t width, height, stride, flags;
static unsigned char *pixels;
static int count, x, y, w, h;
static int digest;

static void fail(const char *message) {
    fprintf(stderr, "%s\n", message);
    exit(1);
}

static void capture(void);

static void format(void *data, struct zwlr_screencopy_frame_v1 *frame,
                   uint32_t kind, uint32_t cols, uint32_t rows, uint32_t pitch) {
    if (kind != WL_SHM_FORMAT_XRGB8888 && kind != WL_SHM_FORMAT_ARGB8888)
        fail("unsupported capture format");
    if (!buffer) {
        width = cols;
        height = rows;
        stride = pitch;
        int fd = memfd_create("rollout-capture", MFD_CLOEXEC);
        size_t len = (size_t)height * stride;
        if (fd < 0 || ftruncate(fd, len) != 0) fail("cannot allocate capture buffer");
        pixels = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (pixels == MAP_FAILED) fail("cannot map capture buffer");
        struct wl_shm_pool *pool = wl_shm_create_pool(shm, fd, len);
        buffer = wl_shm_pool_create_buffer(pool, 0, width, height, stride, kind);
        wl_shm_pool_destroy(pool);
        close(fd);
    }
    if (cols != width || rows != height || pitch != stride)
        fail("capture size changed");
    zwlr_screencopy_frame_v1_copy(frame, buffer);
}

static void orientation(void *data, struct zwlr_screencopy_frame_v1 *frame, uint32_t mask) {
    flags = mask;
}

static void ready(void *data, struct zwlr_screencopy_frame_v1 *frame,
                  uint32_t hi, uint32_t lo, uint32_t ns) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    uint64_t arrival = (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
    uint64_t stamp = (((uint64_t)hi << 32) | lo) * 1000000000 + ns;
    if (digest) {
        uint64_t silhouette = 0, content = 0;
        unsigned bottom = 0, painted_total = 0;
        unsigned char *bg = pixels + (flags & ZWLR_SCREENCOPY_FRAME_V1_FLAGS_Y_INVERT ? 0 : height - 1) * stride;
        for (unsigned row = 0; row < height; row += 2) {
            unsigned index = flags & ZWLR_SCREENCOPY_FRAME_V1_FLAGS_Y_INVERT ? height - row - 1 : row;
            unsigned painted_count = 0;
            for (unsigned col = 0; col < width; col += 2) {
                unsigned char *p = pixels + index * stride + col * 4;
                int painted = abs(p[0] - bg[0]) > 8 || abs(p[1] - bg[1]) > 8 || abs(p[2] - bg[2]) > 8;
                silhouette = silhouette * UINT64_C(1099511628211) ^ (unsigned)painted;
                painted_count += painted;
                content = content * UINT64_C(1099511628211) ^ (p[0] | (p[1] << 8) | (p[2] << 16));
            }
            painted_total += painted_count;
            if (painted_count >= 16) bottom = row;
        }
        printf("%" PRIu64 " %" PRIu64 " %" PRIu64 " %" PRIu64 " %u %u\n", stamp, arrival, silhouette, content, bottom,
               painted_total);
    } else {
        printf("%u %u %" PRIu64 " %" PRIu64 "\n", width, height, stamp, arrival);
        for (unsigned row = 0; row < height; row++) {
            unsigned index = flags & ZWLR_SCREENCOPY_FRAME_V1_FLAGS_Y_INVERT ? height - row - 1 : row;
            if (fwrite(pixels + index * stride, 4, width, stdout) != width) fail("capture write failed");
        }
    }
    fflush(stdout);
    zwlr_screencopy_frame_v1_destroy(frame);
    if (--count) capture();
}

static void failed(void *data, struct zwlr_screencopy_frame_v1 *frame) {
    fail("compositor rejected screencopy frame");
}

static const struct zwlr_screencopy_frame_v1_listener frames = {
    .buffer = format, .flags = orientation, .ready = ready, .failed = failed,
};

static void capture(void) {
    struct zwlr_screencopy_frame_v1 *frame =
        zwlr_screencopy_manager_v1_capture_output_region(manager, 0, output, x, y, w, h);
    zwlr_screencopy_frame_v1_add_listener(frame, &frames, NULL);
}

static void name(void *data, struct wl_output *candidate, const char *name) {
    if (!strcmp(output_name, name)) output = candidate;
}

static void geometry(void *d, struct wl_output *o, int32_t x, int32_t y, int32_t w, int32_t h,
                     int32_t subpixel, const char *make, const char *model, int32_t transform) {}
static void mode(void *d, struct wl_output *o, uint32_t flags, int32_t w, int32_t h, int32_t refresh) {}
static void done(void *d, struct wl_output *o) {}
static void scale(void *d, struct wl_output *o, int32_t factor) {}
static void description(void *d, struct wl_output *o, const char *text) {}

static const struct wl_output_listener output_events = {
    .geometry = geometry, .mode = mode, .done = done, .scale = scale,
    .name = name, .description = description,
};

static void global(void *data, struct wl_registry *registry, uint32_t name,
                   const char *interface, uint32_t version) {
    if (!strcmp(interface, "wl_shm"))
        shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    if (!strcmp(interface, "wl_output")) {
        if (output_name && version >= 4) {
            struct wl_output *candidate = wl_registry_bind(registry, name, &wl_output_interface, 4);
            wl_output_add_listener(candidate, &output_events, NULL);
        } else if (!output_name && !output) {
            output = wl_registry_bind(registry, name, &wl_output_interface, 1);
        }
    }
    if (!strcmp(interface, "zwlr_screencopy_manager_v1"))
        manager = wl_registry_bind(registry, name, &zwlr_screencopy_manager_v1_interface, 1);
}

static void removed(void *data, struct wl_registry *registry, uint32_t name) {}
static const struct wl_registry_listener globals = {global, removed};

int main(int argc, char **argv) {
    if ((argc != 6 && argc != 7) || (count = atoi(argv[1])) <= 0)
        fail("usage: capture count x y width height [output-name]");
    x = atoi(argv[2]);
    y = atoi(argv[3]);
    w = atoi(argv[4]);
    h = atoi(argv[5]);
    output_name = argv[6];
    digest = getenv("MITHSHELL_TEST_CAPTURE_DIGEST") != NULL;
    struct wl_display *display = wl_display_connect(NULL);
    if (!display) fail("cannot connect to Wayland");
    wl_registry_add_listener(wl_display_get_registry(display), &globals, NULL);
    if (wl_display_roundtrip(display) < 0 || (output_name && wl_display_roundtrip(display) < 0)
        || !shm || !output || !manager) fail("missing capture globals or requested output");
    capture();
    while (count)
        if (wl_display_dispatch(display) < 0) fail("Wayland disconnected");
    wl_display_disconnect(display);
    return 0;
}
