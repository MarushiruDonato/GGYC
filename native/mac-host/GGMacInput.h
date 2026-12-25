#pragma once

#include <stddef.h>
#include <stdint.h>

int gg_input_access(int request);
// Only remote events are synthesized. No event tap or local input monitoring.
void gg_post_key(uint16_t code, int down, int repeat, uint8_t modifiers);
void gg_post_unicode(const uint16_t *chars, size_t len);
void gg_post_mouse(double x, double y, int button, int action, int clicks, uint8_t modifiers);
void gg_post_scroll(double x, double y, int32_t dx, int32_t dy, uint8_t modifiers);
