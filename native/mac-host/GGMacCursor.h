#pragma once

#include <stddef.h>
#include <stdint.h>

// Always invoked on the main queue once queued. On failure/unavailable, rgba is NULL.
typedef void (*GGCursorShapeCallback)(void *ctx, const uint8_t *rgba, size_t len,
                                      int w, int h, int hot_x, int hot_y, int scale_pct);

int gg_cursor_position(double *x, double *y, int *visible);
int gg_cursor_main_alive(int timeout_ms);
void gg_cursor_request_shape(GGCursorShapeCallback cb, void *ctx);
// Changes after every display reconfiguration. Needs a running main run loop.
uint32_t gg_cursor_display_generation(void);
