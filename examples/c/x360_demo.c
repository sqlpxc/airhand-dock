/*
 * Plugs a virtual Xbox 360 controller, moves the left stick in a circle and presses A for a few
 * seconds, printing rumble from the host. Also the C API smoke test run in CI.
 *
 *   x360_demo            native backend (usbip-win2 / vhci-hcd)
 *   x360_demo export     USB/IP server on 127.0.0.1:0 only (no driver needed)
 *
 * Build (Windows):  cl /I include examples\c\x360_demo.c airhand_dock.dll.lib
 * Build (Linux):    cc -I include examples/c/x360_demo.c -L. -lairhand_dock -lm
 */
#include <math.h>
#include <stdio.h>
#include <string.h>

#include "airhand_dock.h"

#ifdef _WIN32
#include <windows.h>
static void sleep_ms(unsigned ms) { Sleep(ms); }
#else
#include <time.h>
static void sleep_ms(unsigned ms) {
    struct timespec ts = {ms / 1000, (long)(ms % 1000) * 1000000L};
    nanosleep(&ts, NULL);
}
#endif

static int check(int32_t rc, const char *what) {
    if (rc != AHD_OK) {
        char msg[512];
        ahd_last_error(msg, sizeof msg);
        fprintf(stderr, "%s failed (%d): %s\n", what, rc, msg);
    }
    return rc == AHD_OK;
}

static void on_output(void *user, const ahd_x360_output *out) {
    int *calls = (int *)user;
    ++*calls;
    printf("output: rumble %u/%u, led %u, player %u\n", out->large_motor, out->small_motor, out->led,
           out->player);
}

int main(int argc, char **argv) {
    int export_only = argc > 1 && strcmp(argv[1], "export") == 0;
    printf("airhand-dock %s (API %u)\n", ahd_version(), ahd_api_version());

    ahd_status status;
    memset(&status, 0, sizeof status);
    status.struct_size = sizeof status;
    uint32_t backend = export_only ? AHD_BACKEND_EXPORT : AHD_BACKEND_AUTO;
    if (!check(ahd_status_get(backend, &status), "ahd_status_get")) return 1;
    printf("backend %u: available %u, driver \"%s\", problem \"%s\"\n", status.backend, status.available,
           status.driver, status.problem);

    ahd_dock_options options;
    ahd_dock_options_init(&options);
    options.backend = backend;
    if (export_only) options.listen = "127.0.0.1:0";
    ahd_dock *dock = NULL;
    if (!check(ahd_dock_open(&options, &dock), "ahd_dock_open")) return 1;

    ahd_x360 *pad = NULL;
    if (!check(ahd_x360_plug(dock, NULL, &pad), "ahd_x360_plug")) return 1;
    ahd_dock_close(dock); /* the pad keeps the backend alive */

    char busid[32];
    ahd_x360_busid(pad, busid, sizeof busid);
    printf("plugged as %s, connected %d\n", busid, ahd_x360_is_connected(pad));

    int calls = 0;
    if (!check(ahd_x360_set_output_callback(pad, on_output, &calls), "ahd_x360_set_output_callback")) return 1;

    /* Wrong arguments fail cleanly and explain why. */
    if (ahd_x360_set_state(pad, NULL) != AHD_E_INVALID_ARGUMENT) return 1;
    char msg[64];
    if (ahd_last_error(msg, sizeof msg) == 0) return 1;

    int frames = export_only ? 10 : 300;
    for (int i = 0; i < frames; i++) {
        ahd_x360_state s;
        memset(&s, 0, sizeof s);
        double a = i * 0.05;
        s.left_x = (int16_t)(cos(a) * 32767);
        s.left_y = (int16_t)(sin(a) * 32767);
        s.right_trigger = (uint8_t)(i % 256);
        if ((i / 50) % 2 == 0) s.buttons = AHD_X360_A;
        if (!check(ahd_x360_set_state(pad, &s), "ahd_x360_set_state")) return 1;
        sleep_ms(10);
    }

    ahd_x360_output out;
    if (!check(ahd_x360_get_output(pad, &out), "ahd_x360_get_output")) return 1;
    printf("last output: rumble %u/%u, player %u; %d callback(s)\n", out.large_motor, out.small_motor, out.player,
           calls);
    ahd_x360_unplug(pad);
    printf("unplugged\n");
    return 0;
}
