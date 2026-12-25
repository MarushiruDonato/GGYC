#pragma once

#include <stddef.h>
#include <stdint.h>

int64_t gg_pb_change_count(void);
// Returns 1 on success, 0 if pasteboard unavailable.
int gg_pb_inspect(int *has_text, int *has_image, int *has_files, int *excluded, int *internal);
// Return codes: 0 = ok, 1 = empty/unavailable, 2 = too large. Caller frees *out_ptr via gg_pb_free.
int gg_pb_read_text(uint8_t **out_ptr, size_t *out_len, size_t max_bytes);
int gg_pb_read_png(uint8_t **out_ptr, size_t *out_len, uint32_t max_dim,
                   size_t max_decoded_bytes, size_t max_wire_bytes);
// Atomic write guarded by expected_change_count (pass < 0 to skip guard).
// Returns new changeCount >= 0 on success, -1 if changeCount changed or write failed.
int64_t gg_pb_write_text(const uint8_t *utf8, size_t len, int64_t expected_change_count);
int64_t gg_pb_write_png(const uint8_t *png, size_t len, int64_t expected_change_count);
void gg_pb_free(void *ptr);
