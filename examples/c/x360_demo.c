/*
 * Plugs a virtual Xbox 360 controller, moves the left stick in a circle and presses A for a few
 * seconds, printing rumble from the host; then plugs a microphone and plays a tone into it for a
 * few seconds, then shows a gray video frame. Also the C API smoke test run in CI.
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

    /* A microphone playing 440 Hz, kept 40 ms ahead as a live source would. */
    if (!check(ahd_dock_open(&options, &dock), "ahd_dock_open")) return 1;
    ahd_mic_options mic_options;
    ahd_mic_options_init(&mic_options);
    mic_options.product = "airhand-dock C Demo Microphone";
    ahd_mic *mic = NULL;
    if (!check(ahd_mic_plug(dock, &mic_options, &mic), "ahd_mic_plug")) return 1;
    ahd_dock_close(dock);
    ahd_mic_busid(mic, busid, sizeof busid);
    printf("plugged a microphone as %s\n", busid);
    if (ahd_mic_write(mic, NULL, 1) != AHD_E_INVALID_ARGUMENT) return 1;

    int16_t tone[480];
    long sample = 0;
    ahd_mic_status mic_status;
    memset(&mic_status, 0, sizeof mic_status);
    mic_status.struct_size = sizeof mic_status;
    for (int i = 0; i < frames; i++) {
        if (!check(ahd_mic_get_status(mic, &mic_status), "ahd_mic_get_status")) return 1;
        while (mic_status.queued < 1920) {
            for (int n = 0; n < 480; n++, sample++) tone[n] = (int16_t)(sin(sample * 0.0575958) * 8000);
            int32_t taken = ahd_mic_write(mic, tone, 480);
            if (taken < 0) {
                check(taken, "ahd_mic_write");
                return 1;
            }
            mic_status.queued += (uint32_t)taken;
        }
        sleep_ms(10);
    }
    printf("microphone: %u of %u frames queued, streaming %u, muted %u, volume %.1f dB\n", mic_status.queued,
           mic_status.capacity, mic_status.streaming, mic_status.muted, mic_status.volume_db);
    ahd_mic_unplug(mic);
    printf("unplugged\n");

    /* A camera, fed from packed NV12 just as from a decoder. */
    if (!check(ahd_dock_open(&options, &dock), "ahd_dock_open")) return 1;
    ahd_camera_options mode;
    ahd_camera_options_init(&mode);
    mode.product = "airhand-dock C Demo Camera";
    mode.format = AHD_VIDEO_NV12;
    ahd_camera *camera = NULL;
    if (!check(ahd_camera_plug(dock, &mode, &camera), "ahd_camera_plug")) return 1;
    ahd_dock_close(dock);
    ahd_camera_status video;
    memset(&video, 0, sizeof video);
    video.struct_size = sizeof video;
    if (!check(ahd_camera_get_status(camera, &video), "ahd_camera_get_status")) return 1;
    static uint8_t gray[1280 * 720 * 3 / 2];
    if (video.max_frame_bytes != sizeof gray) return 1;
    memset(gray, 128, sizeof gray);
    if (ahd_camera_write(camera, gray, sizeof gray - 1) != AHD_E_INVALID_ARGUMENT) return 1;
    if (!check(ahd_camera_write(camera, gray, sizeof gray), "ahd_camera_write")) return 1;
    ahd_camera_busid(camera, busid, sizeof busid);
    printf("plugged a camera as %s\n", busid);
    if (!export_only) sleep_ms(3000);
    if (!check(ahd_camera_clear(camera), "ahd_camera_clear")) return 1;
    ahd_camera_unplug(camera);
    return 0;
}
