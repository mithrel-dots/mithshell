#include <assert.h>
#include <linux/input-event-codes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>
#include "virtual-pointer.h"

static struct zwlr_virtual_pointer_manager_v1 *manager;
static void global(void *data, struct wl_registry *registry, uint32_t name,
                   const char *interface, uint32_t version) {
    (void)data;
    (void)version;
    if (strcmp(interface, "zwlr_virtual_pointer_manager_v1") == 0)
        manager = wl_registry_bind(registry, name,
                                  &zwlr_virtual_pointer_manager_v1_interface, 1);
}
static void removed(void *data, struct wl_registry *registry, uint32_t name) {
    (void)data; (void)registry; (void)name;
}
static uint32_t now_ms(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (uint32_t)(now.tv_sec * 1000 + now.tv_nsec / 1000000);
}
int main(int argc, char **argv) {
    assert(argc == 5 || argc == 6);
    struct wl_display *display = wl_display_connect(NULL);
    assert(display);
    struct wl_registry *registry = wl_display_get_registry(display);
    const struct wl_registry_listener listener = {global, removed};
    wl_registry_add_listener(registry, &listener, NULL);
    wl_display_roundtrip(display);
    assert(manager);
    struct zwlr_virtual_pointer_v1 *pointer =
        zwlr_virtual_pointer_manager_v1_create_virtual_pointer(manager, NULL);
    const char *action = argc == 6 ? argv[5] : "left";
    int tap = strcmp(action, "tap") == 0;
    const uint32_t width = atoi(argv[3]), height = atoi(argv[4]);
    struct timespec input_at;
    clock_gettime(CLOCK_MONOTONIC, &input_at);
    if (getenv("MITHSHELL_TEST_POINTER_TIMESTAMP"))
        printf("%llu\n", (unsigned long long)input_at.tv_sec * 1000000000 + input_at.tv_nsec);
    zwlr_virtual_pointer_v1_motion_absolute(pointer, now_ms(), atoi(argv[1]), atoi(argv[2]), width, height);
    zwlr_virtual_pointer_v1_frame(pointer);
    wl_display_roundtrip(display);
    if (!tap)
        usleep(80000);
    int drag = strcmp(action, "drag") == 0;
    if (strcmp(action, "wheel-down") == 0 || strcmp(action, "wheel-right") == 0) {
        uint32_t axis = strcmp(action, "wheel-right") == 0 ?
            WL_POINTER_AXIS_HORIZONTAL_SCROLL : WL_POINTER_AXIS_VERTICAL_SCROLL;
        zwlr_virtual_pointer_v1_axis_source(pointer, WL_POINTER_AXIS_SOURCE_WHEEL);
        zwlr_virtual_pointer_v1_axis_discrete(pointer, now_ms(), axis, wl_fixed_from_int(10), 1);
        zwlr_virtual_pointer_v1_frame(pointer);
    } else if (tap || drag || strcmp(action, "left") == 0 || strcmp(action, "middle") == 0 || strcmp(action, "right") == 0) {
        uint32_t button = BTN_LEFT;
        if (strcmp(action, "right") == 0)
            button = BTN_RIGHT;
        else if (strcmp(action, "middle") == 0)
            button = BTN_MIDDLE;
        zwlr_virtual_pointer_v1_button(pointer, now_ms(), button, 1);
        zwlr_virtual_pointer_v1_frame(pointer);
        wl_display_roundtrip(display);
        if (drag) {
            // Keep the same pressed device across motions; EOF means release.
            puts("down");
            fflush(stdout);
            unsigned x, y;
            while (scanf("%u %u", &x, &y) == 2) {
                assert(x < width && y < height);
                zwlr_virtual_pointer_v1_motion_absolute(pointer, now_ms(), x, y, width, height);
                zwlr_virtual_pointer_v1_frame(pointer);
                wl_display_roundtrip(display);
                puts("moved");
                fflush(stdout);
            }
            assert(feof(stdin));
        } else if (!tap) {
            usleep(80000);
        }
        zwlr_virtual_pointer_v1_button(pointer, now_ms(), button, 0);
        zwlr_virtual_pointer_v1_frame(pointer);
    }
    if (strcmp(action, "move-only") != 0) {
        wl_display_roundtrip(display);
        if (!tap)
            usleep(80000);
    }
    zwlr_virtual_pointer_v1_destroy(pointer);
    wl_display_roundtrip(display);
    wl_display_disconnect(display);
}
