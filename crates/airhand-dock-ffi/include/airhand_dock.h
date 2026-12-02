/*
 * airhand-dock C API
 *
 * Virtual USB devices served over USB/IP and attached by usbip-win2 (Windows) or vhci-hcd
 * (Linux; without root, devices with a built-in driver are exposed through uinput). Link against airhand_dock.dll (import library airhand_dock.dll.lib) or
 * libairhand_dock.so; or statically against airhand_dock.lib / libairhand_dock.a, which also
 * needs the system libraries listed in the README ("C API").
 *
 * Conventions
 *   - Functions returning int32_t return AHD_OK (0) on success or a negative AHD_E_* code.
 *     ahd_last_error() then describes the failure (per thread).
 *   - Handles are opaque. A handle may be used from several threads at once, except that a
 *     handle must not be used while (or after) it is being closed / unplugged.
 *   - Structs passed in or out start with struct_size where they may grow; set it to
 *     sizeof(the struct), or use the *_init function.
 *   - Strings are UTF-8 and NUL terminated.
 */
#ifndef AIRHAND_DOCK_H
#define AIRHAND_DOCK_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(_WIN32) && !defined(AHD_STATIC)
#define AHD_API __declspec(dllimport)
#else
#define AHD_API
#endif

/* Version of this API. Incremented only on incompatible changes. */
#define AHD_API_VERSION 1

/* Result codes. */
#define AHD_OK 0
#define AHD_E_INVALID_ARGUMENT -1
#define AHD_E_BACKEND_UNAVAILABLE -2  /* usbip-win2 not installed / vhci-hcd or uinput not loaded */
#define AHD_E_DRIVER_INCOMPATIBLE -3  /* unknown usbip-win2 release and no usbip.exe */
#define AHD_E_PERMISSION_DENIED -4    /* e.g. vhci-hcd needs root, /dev/uinput not accessible */
#define AHD_E_ATTACH_FAILED -5
#define AHD_E_TIMEOUT -6
#define AHD_E_IO -7
#define AHD_E_NO_FREE_SLOT -8
#define AHD_E_CLOSED -9
#define AHD_E_UNSUPPORTED -10         /* backend not available on this platform */
#define AHD_E_PANIC -100              /* internal error; the handle should be closed */

/* Backends. */
#define AHD_BACKEND_AUTO 0       /* usbip-win2 on Windows; vhci-hcd (root) or else uinput on Linux */
#define AHD_BACKEND_USBIP_WIN2 1
#define AHD_BACKEND_VHCI_HCD 2
#define AHD_BACKEND_EXPORT 3     /* USB/IP server only, attach with `usbip attach` */
#define AHD_BACKEND_UINPUT 4     /* Linux without root: Xbox 360 controllers through /dev/uinput */

typedef struct ahd_dock ahd_dock;
typedef struct ahd_x360 ahd_x360;

/* Library version, e.g. "0.1.0". Never NULL, never freed. */
AHD_API const char *ahd_version(void);

/* AHD_API_VERSION of the loaded library. */
AHD_API uint32_t ahd_api_version(void);

/*
 * Copies the message of the last failed call on this thread into buf (truncated, always NUL
 * terminated when len > 0). Returns the full message length including the NUL; 0 if there is
 * none. buf may be NULL to query the length.
 */
AHD_API size_t ahd_last_error(char *buf, size_t len);

/* ---- Backend status ---------------------------------------------------------------------- */

typedef struct ahd_status {
    uint32_t struct_size;
    uint32_t backend;      /* the backend checked, AHD_BACKEND_AUTO resolved */
    uint8_t available;     /* 1 if a dock with this backend can be opened */
    uint8_t reason;        /* why not: an AHD_E_* code negated (2 = backend unavailable); 0 if available */
    uint8_t reserved[2];
    char driver[128];      /* what was found, e.g. "usbip-win2 (0.9.8.1 request layout)" */
    char problem[256];     /* why it is not available, or "" */
} ahd_status;

/* Checks a backend without side effects. out->struct_size must be set. */
AHD_API int32_t ahd_status_get(uint32_t backend, ahd_status *out);

/* ---- Dock -------------------------------------------------------------------------------- */

typedef struct ahd_dock_options {
    uint32_t struct_size;
    uint32_t backend;            /* AHD_BACKEND_*; default AUTO */
    uint32_t attach_timeout_ms;  /* 0: default (10000) */
    const char *listen;          /* USB/IP server address "ip:port", NULL for the default */
    uint8_t low_latency;         /* usbip-win2 receive mode; default 1 */
    uint8_t restrict_importers;  /* usbip-win2: only the kernel may import; default 1 */
    uint8_t max_devices;         /* 1-255; 0: default (16) */
    uint8_t reserved;
} ahd_dock_options;

/* Fills *options with the defaults (struct_size included). */
AHD_API void ahd_dock_options_init(ahd_dock_options *options);

/* Opens a dock. options may be NULL for the defaults. */
AHD_API int32_t ahd_dock_open(const ahd_dock_options *options, ahd_dock **out);

/*
 * Closes the dock handle. Devices plugged through it stay plugged until they are unplugged;
 * the backend is released after the last one.
 */
AHD_API void ahd_dock_close(ahd_dock *dock);

/* ---- Xbox 360 controller ----------------------------------------------------------------- */

/* Buttons, the XInput XINPUT_GAMEPAD_* bits. */
#define AHD_X360_DPAD_UP 0x0001
#define AHD_X360_DPAD_DOWN 0x0002
#define AHD_X360_DPAD_LEFT 0x0004
#define AHD_X360_DPAD_RIGHT 0x0008
#define AHD_X360_START 0x0010
#define AHD_X360_BACK 0x0020
#define AHD_X360_LEFT_THUMB 0x0040
#define AHD_X360_RIGHT_THUMB 0x0080
#define AHD_X360_LEFT_SHOULDER 0x0100
#define AHD_X360_RIGHT_SHOULDER 0x0200
#define AHD_X360_GUIDE 0x0400
#define AHD_X360_A 0x1000
#define AHD_X360_B 0x2000
#define AHD_X360_X 0x4000
#define AHD_X360_Y 0x8000

/* The state of every control; the same layout as XInput's XINPUT_GAMEPAD. Y is positive up. */
typedef struct ahd_x360_state {
    uint16_t buttons;
    uint8_t left_trigger;
    uint8_t right_trigger;
    int16_t left_x;
    int16_t left_y;
    int16_t right_x;
    int16_t right_y;
} ahd_x360_state;

/* What the host sent the pad. */
typedef struct ahd_x360_output {
    uint8_t large_motor;  /* left, low-frequency rumble motor, 0-255 */
    uint8_t small_motor;  /* right, high-frequency rumble motor, 0-255 */
    uint8_t led;          /* LED ring animation as sent by the host */
    uint8_t player;       /* player number 1-4 shown by the LED (XInput user index + 1), 0 if none */
} ahd_x360_output;

/*
 * Rumble / LED callback. Runs on an internal thread; keep it short. It may call
 * ahd_x360_set_state, but must not call ahd_x360_set_output_callback or ahd_x360_unplug.
 * Called with all zeros when the host lets go of the pad.
 */
typedef void (*ahd_x360_output_fn)(void *user, const ahd_x360_output *output);

/*
 * Creates a wired Xbox 360 controller and plugs it in. Blocks until the OS has the device.
 * serial: USB serial number (ASCII letters and digits), or NULL for none (recommended: Windows
 * then tells pads apart by port, so any number can be plugged at once).
 */
AHD_API int32_t ahd_x360_plug(ahd_dock *dock, const char *serial, ahd_x360 **out);

/* Sets the state of every control. Sends a report to the host right away if it changed. */
AHD_API int32_t ahd_x360_set_state(ahd_x360 *pad, const ahd_x360_state *state);

/* The rumble / LED state the host last set. */
AHD_API int32_t ahd_x360_get_output(const ahd_x360 *pad, ahd_x360_output *out);

/*
 * Sets (or with fn == NULL removes) the output callback. When this returns, a previous callback
 * has finished and will not be called again, so its user data may be freed.
 */
AHD_API int32_t ahd_x360_set_output_callback(ahd_x360 *pad, ahd_x360_output_fn fn, void *user);

/* 1 if a host is connected to the pad, 0 if not, negative on error. */
AHD_API int32_t ahd_x360_is_connected(const ahd_x360 *pad);

/* The USB/IP bus id ("<bus>-<dev>"); same buffer rules as ahd_last_error. */
AHD_API size_t ahd_x360_busid(const ahd_x360 *pad, char *buf, size_t len);

/* Unplugs the pad and frees the handle. No callback runs after this returns. */
AHD_API void ahd_x360_unplug(ahd_x360 *pad);

#ifdef __cplusplus
}
#endif

#endif /* AIRHAND_DOCK_H */
