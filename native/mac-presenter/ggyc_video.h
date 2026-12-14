#pragma once

#include <stddef.h>
#include <stdint.h>

// The public GstMetaInfo prefix and applemedia/corevideobuffer.h (GStreamer 1.28).
// No probing guessed offsets or passing unverified values to CoreFoundation.
typedef struct {
    size_t api, type, size;
} PwpMetaInfo;

typedef struct {
    unsigned flags;
    const PwpMetaInfo *info;
    const void *cvbuf;
    const void *pixbuf;
} PwpCoreVideoMeta;

static inline const void *pwp_pixel_buffer(const PwpMetaInfo *registered, const PwpCoreVideoMeta *meta)
{
    if (!registered || !meta || registered->size != sizeof(*meta) ||
        meta->info != registered || meta->cvbuf != meta->pixbuf)
        return NULL;
    return meta->pixbuf;
}

static inline int pwp_plane_fits(size_t size, size_t offset, int stride, int row_bytes, int rows)
{
    if (rows <= 0 || row_bytes <= 0 || stride < row_bytes || offset > size ||
        (size_t)row_bytes > size - offset)
        return 0;
    return (size_t)(rows - 1) <= (size - offset - (size_t)row_bytes) / (size_t)stride;
}
