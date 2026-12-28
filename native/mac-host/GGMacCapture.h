#pragma once

#include <stddef.h>
#include <stdint.h>

typedef struct {
    uint32_t id, width, height;
    int32_t x, y, points_w, points_h;
} GGDisplay;

typedef struct {
    uint32_t display, width, height, fps, kbps, key_interval;
    int32_t hevc, test, keep_awake, compact_refresh;
    // Include this app's own playback in the captured system audio.
    int32_t relay_playback;
    int32_t cursor_embedded;
} GGStreamParams;

// The data pointer is borrowed for the duration of the call. A false result
// means the video queue overflowed and the next frame must be independent.
typedef int (*GGFrameHandler)(void *context, const uint8_t *bytes, size_t length,
                              int keyframe, uint32_t capture_us, uint32_t encode_us,
                              const char *error);

// A null packet queries the current subscription (0 = muted). A packet is
// accepted only for the same subscription that supplied the PCM samples.
typedef uint64_t (*GGAudioHandler)(void *context, uint64_t generation,
                                   const uint8_t *packet, size_t length);
typedef void (*GGDiagnosticHandler)(const char *message);
typedef void (*GGGateWait)(const void *context);

size_t gg_displays(GGDisplay *displays, size_t capacity);
int gg_screen_access(int request);
// Logged in and on console, locked or not.
int gg_session_active(void);
// Same, and not locked.
int gg_desktop_active(void);
// Turns a sleeping display on without waiting for it.
void gg_wake_display(void);
int gg_hardware_encoder(int hevc);
void *gg_capture_create(const GGStreamParams *params, GGFrameHandler handler, GGAudioHandler audio,
                        GGDiagnosticHandler diagnostic, GGGateWait gateWait, void *context,
                        char *error, size_t errorSize);
int gg_capture_bitrate(void *handle, uint32_t kbps);
void gg_capture_keyframe(void *handle);
void gg_capture_set_cursor_embedded(void *handle, int embedded);
// Synchronous callback barrier. The caller can free context on return.
void gg_capture_stop(void *handle);
