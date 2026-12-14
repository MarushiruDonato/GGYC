// Portable regression tests. Run with cc -std=c11 tests/video.c -o video && ./video
#include "../ggyc_video.h"
#include <assert.h>

int main(void)
{
    int pixel = 0;
    PwpMetaInfo known = {1, 2, sizeof(PwpCoreVideoMeta)};
    PwpMetaInfo other = known;
    PwpCoreVideoMeta meta = {0, &known, &pixel, &pixel};
    assert(pwp_pixel_buffer(&known, &meta) == &pixel);
    assert(!pwp_pixel_buffer(&other, &meta));
    assert(!pwp_pixel_buffer(&known, NULL));
    known.size--;
    assert(!pwp_pixel_buffer(&known, &meta));
    known.size++;
    meta.cvbuf = &other;
    assert(!pwp_pixel_buffer(&known, &meta));

    assert(pwp_plane_fits(16, 0, 4, 4, 4));
    assert(pwp_plane_fits(20, 8, 8, 4, 2));
    assert(!pwp_plane_fits(19, 8, 8, 4, 2));
    assert(!pwp_plane_fits(16, SIZE_MAX, 4, 4, 4));
    assert(!pwp_plane_fits(SIZE_MAX, SIZE_MAX - 4, 4, 4, 2));
    assert(!pwp_plane_fits(16, 0, -1, 4, 2));
    assert(!pwp_plane_fits(16, 0, 3, 4, 2));
    assert(!pwp_plane_fits(16, 0, 4, 0, 2));
    return 0;
}
