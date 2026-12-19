#define _GNU_SOURCE
/* Record one output as a constant-rate raw BGRx stream, for record-flows.py.
 *
 *   record-flows OUTPUT START_NS FPS STAMPS > raw-video     (close stdin to stop)
 *
 * ext-image-copy-capture completes a frame only when the output was damaged, so recording never
 * makes the compositor repaint. Each frame lands in the refresh slot of its presentation time
 * and static periods repeat the last frame. STAMPS gets "slot presentation_ns" per real frame
 * and finally "stalled MS", the time the encoder left no free buffer to capture into. */
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <math.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>
#include "ext-image-capture-source-v1.h"
#include "ext-image-copy-capture-v1.h"

#define RING 60 /* a second of slack for an encoder on a busy machine */
struct buffer {
    struct wl_buffer *handle;
    unsigned char *pixels;
    int64_t stamp;
    int busy;
};
static struct buffer ring[RING];
static struct wl_shm *shm;
static struct wl_output *output;
static const char *output_name;
static struct ext_output_image_capture_source_manager_v1 *sources;
static struct ext_image_copy_capture_manager_v1 *manager;
static struct ext_image_copy_capture_session_v1 *session;
static uint32_t width, height, format = UINT32_MAX;
static size_t size;
static int64_t start_ns;
static double period;
static FILE *stamps;

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t wake = PTHREAD_COND_INITIALIZER;
static int queue[RING], queued, stopping, current = -1, starved;

static void fail(const char *message) {
    fprintf(stderr, "record-flows: %s\n", message);
    exit(1);
}

static int64_t now_ns(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (int64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

static void emit(const struct buffer *buffer) {
    for (size_t done = 0; done < size;) {
        ssize_t n = write(STDOUT_FILENO, buffer->pixels + done, size - done);
        if (n < 0 && errno != EINTR) fail("the encoder closed the video pipe");
        if (n > 0) done += n;
    }
}

static void *writer(void *unused) {
    int64_t next = 0, last_slot = 0, last_stamp = 0;
    int shown = -1;
    for (;;) {
        pthread_mutex_lock(&lock);
        if (!queued && !stopping) {
            struct timespec until;
            clock_gettime(CLOCK_REALTIME, &until);
            until.tv_nsec += 50000000;
            until.tv_sec += until.tv_nsec / 1000000000;
            until.tv_nsec %= 1000000000;
            pthread_cond_timedwait(&wake, &lock, &until);
        }
        int index = -1, stop = stopping && !queued;
        if (queued) {
            index = queue[0];
            memmove(queue, queue + 1, --queued * sizeof *queue);
        }
        pthread_mutex_unlock(&lock);

        if (index >= 0) {
            int64_t stamp = ring[index].stamp;
            int64_t clock_slot = llround((stamp - start_ns) / period);
            int64_t step = llround((stamp - last_stamp) / period);
            /* Within a burst count refreshes from the previous frame: rounding each frame against
             * the wall clock would drop and repeat frames whenever the refresh phase sits near a
             * slot boundary. Idle gaps resynchronize. */
            int64_t slot = shown >= 0 && step <= 3 ? last_slot + (step > 1 ? step : 1) : clock_slot;
            if (llabs(slot - clock_slot) > 3) slot = clock_slot;
            if (slot < next) slot = next;
            for (; next < slot; next++) emit(&ring[shown >= 0 ? shown : index]);
            emit(&ring[index]);
            next = slot + 1;
            last_slot = slot;
            last_stamp = stamp;
            fprintf(stamps, "%" PRId64 " %" PRId64 "\n", slot, stamp);
            pthread_mutex_lock(&lock);
            if (shown >= 0) ring[shown].busy = 0;
            pthread_mutex_unlock(&lock);
            shown = index;
        } else if (shown >= 0) {
            /* Keep the encoder fed while nothing changes, staying behind frames still in flight. */
            int64_t until = (int64_t)((now_ns() - start_ns) / period) - (stop ? 0 : 6);
            for (; next < until; next++) emit(&ring[shown]);
        }
        if (stop) return NULL;
    }
}

static void capture(void);

static void transform(void *d, struct ext_image_copy_capture_frame_v1 *f, uint32_t t) {
    if (t != WL_OUTPUT_TRANSFORM_NORMAL) fail("unexpected output transform");
}
static void damage(void *d, struct ext_image_copy_capture_frame_v1 *f, int32_t x, int32_t y, int32_t w, int32_t h) {}
static void presented(void *d, struct ext_image_copy_capture_frame_v1 *f, uint32_t hi, uint32_t lo, uint32_t ns) {
    ring[current].stamp = (int64_t)(((uint64_t)hi << 32) | lo) * 1000000000 + ns;
}
static void ready(void *d, struct ext_image_copy_capture_frame_v1 *frame) {
    ext_image_copy_capture_frame_v1_destroy(frame);
    pthread_mutex_lock(&lock);
    queue[queued++] = current;
    pthread_cond_signal(&wake);
    pthread_mutex_unlock(&lock);
    capture();
}
static void failed(void *d, struct ext_image_copy_capture_frame_v1 *f, uint32_t reason) {
    fail(reason == EXT_IMAGE_COPY_CAPTURE_FRAME_V1_FAILURE_REASON_STOPPED ? "the output went away"
                                                                          : "the compositor refused a frame");
}
static const struct ext_image_copy_capture_frame_v1_listener frames = {
    .transform = transform, .damage = damage, .presentation_time = presented, .ready = ready, .failed = failed,
};

static void capture(void) {
    for (current = -1; current < 0;) {
        pthread_mutex_lock(&lock);
        for (int i = 0; i < RING && current < 0; i++)
            if (!ring[i].busy) current = i;
        if (current >= 0) ring[current].busy = 1;
        else starved++;
        pthread_mutex_unlock(&lock);
        if (current < 0) usleep(1000);
    }
    struct ext_image_copy_capture_frame_v1 *frame = ext_image_copy_capture_session_v1_create_frame(session);
    ext_image_copy_capture_frame_v1_add_listener(frame, &frames, NULL);
    ext_image_copy_capture_frame_v1_attach_buffer(frame, ring[current].handle);
    ext_image_copy_capture_frame_v1_damage_buffer(frame, 0, 0, width, height);
    ext_image_copy_capture_frame_v1_capture(frame);
}

static void buffer_size(void *d, struct ext_image_copy_capture_session_v1 *s, uint32_t w, uint32_t h) {
    if (size && (w != width || h != height)) fail("the output changed size");
    width = w;
    height = h;
}
static void shm_format(void *d, struct ext_image_copy_capture_session_v1 *s, uint32_t kind) {
    if (kind == WL_SHM_FORMAT_XRGB8888 || (kind == WL_SHM_FORMAT_ARGB8888 && format == UINT32_MAX)) format = kind;
}
static void dmabuf_device(void *d, struct ext_image_copy_capture_session_v1 *s, struct wl_array *device) {}
static void dmabuf_format(void *d, struct ext_image_copy_capture_session_v1 *s, uint32_t kind, struct wl_array *m) {}
static void constraints(void *d, struct ext_image_copy_capture_session_v1 *s) {
    if (size) return;
    if (format == UINT32_MAX || !width) fail("no 32-bit shared memory capture format");
    size = (size_t)width * height * 4;
    for (int i = 0; i < RING; i++) {
        int fd = memfd_create("record-flows", MFD_CLOEXEC);
        if (fd < 0 || ftruncate(fd, size)) fail("cannot allocate capture buffers");
        ring[i].pixels = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE, fd, 0);
        if (ring[i].pixels == MAP_FAILED) fail("cannot map capture buffers");
        struct wl_shm_pool *pool = wl_shm_create_pool(shm, fd, size);
        ring[i].handle = wl_shm_pool_create_buffer(pool, 0, width, height, width * 4, format);
        wl_shm_pool_destroy(pool);
        close(fd);
    }
    capture();
}
static void stopped(void *d, struct ext_image_copy_capture_session_v1 *s) { fail("the capture session ended"); }
static const struct ext_image_copy_capture_session_v1_listener session_events = {
    .buffer_size = buffer_size, .shm_format = shm_format, .dmabuf_device = dmabuf_device,
    .dmabuf_format = dmabuf_format, .done = constraints, .stopped = stopped,
};

static void name(void *d, struct wl_output *candidate, const char *value) {
    if (!strcmp(output_name, value)) output = candidate;
}
static void geometry(void *d, struct wl_output *o, int32_t x, int32_t y, int32_t w, int32_t h, int32_t s,
                     const char *make, const char *model, int32_t t) {}
static void mode(void *d, struct wl_output *o, uint32_t f, int32_t w, int32_t h, int32_t r) {}
static void done(void *d, struct wl_output *o) {}
static void scale(void *d, struct wl_output *o, int32_t factor) {}
static void description(void *d, struct wl_output *o, const char *text) {}
static const struct wl_output_listener outputs = {
    .geometry = geometry, .mode = mode, .done = done, .scale = scale, .name = name, .description = description,
};

static void global(void *d, struct wl_registry *registry, uint32_t id, const char *interface, uint32_t version) {
    if (!strcmp(interface, "wl_shm")) shm = wl_registry_bind(registry, id, &wl_shm_interface, 1);
    if (!strcmp(interface, "wl_output") && version >= 4)
        wl_output_add_listener(wl_registry_bind(registry, id, &wl_output_interface, 4), &outputs, NULL);
    if (!strcmp(interface, "ext_output_image_capture_source_manager_v1"))
        sources = wl_registry_bind(registry, id, &ext_output_image_capture_source_manager_v1_interface, 1);
    if (!strcmp(interface, "ext_image_copy_capture_manager_v1"))
        manager = wl_registry_bind(registry, id, &ext_image_copy_capture_manager_v1_interface, 1);
}
static void removed(void *d, struct wl_registry *registry, uint32_t id) {}
static const struct wl_registry_listener globals = {global, removed};

int main(int argc, char **argv) {
    if (argc != 5) fail("usage: record-flows OUTPUT START_NS FPS STAMPS");
    output_name = argv[1];
    start_ns = strtoll(argv[2], NULL, 10);
    period = 1e9 / atof(argv[3]);
    if (!(stamps = fopen(argv[4], "w"))) fail("cannot write the frame stamps");
    setlinebuf(stamps);
    fcntl(STDOUT_FILENO, F_SETPIPE_SZ, 1 << 20);
    struct wl_display *display = wl_display_connect(NULL);
    if (!display) fail("cannot connect to Wayland");
    wl_registry_add_listener(wl_display_get_registry(display), &globals, NULL);
    if (wl_display_roundtrip(display) < 0 || wl_display_roundtrip(display) < 0) fail("Wayland disconnected");
    if (!shm || !output || !sources || !manager) fail("missing capture globals or requested output");
    session = ext_image_copy_capture_manager_v1_create_session(
        manager, ext_output_image_capture_source_manager_v1_create_source(sources, output),
        EXT_IMAGE_COPY_CAPTURE_MANAGER_V1_OPTIONS_PAINT_CURSORS);
    ext_image_copy_capture_session_v1_add_listener(session, &session_events, NULL);
    pthread_t thread;
    if (pthread_create(&thread, NULL, writer, NULL)) fail("cannot start the writer");
    struct pollfd fds[] = {{wl_display_get_fd(display), POLLIN, 0}, {STDIN_FILENO, POLLIN, 0}};
    while (!(fds[1].revents & (POLLIN | POLLHUP))) {
        while (wl_display_prepare_read(display)) wl_display_dispatch_pending(display);
        wl_display_flush(display);
        if (poll(fds, 2, -1) < 0 && errno != EINTR) fail("poll");
        if (fds[0].revents & POLLIN) wl_display_read_events(display);
        else wl_display_cancel_read(display);
        if (wl_display_dispatch_pending(display) < 0) fail("Wayland disconnected");
    }
    pthread_mutex_lock(&lock);
    stopping = 1;
    pthread_cond_signal(&wake);
    pthread_mutex_unlock(&lock);
    pthread_join(thread, NULL);
    fprintf(stamps, "stalled %d\n", starved);
    fclose(stamps);
    return 0;
}
