#import "GGMacCursor.h"
#import <Cocoa/Cocoa.h>
#import <CoreGraphics/CoreGraphics.h>
#include <stdatomic.h>

static _Atomic uint32_t gDisplayGeneration;

static void displaysChanged(CGDirectDisplayID __unused display, CGDisplayChangeSummaryFlags flags,
                            void *__unused info) {
    // The begin notification arrives while the old layout is still in place.
    if (!(flags & kCGDisplayBeginConfigurationFlag)) atomic_fetch_add(&gDisplayGeneration, 1);
}

uint32_t gg_cursor_display_generation(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        dispatch_async(dispatch_get_main_queue(), ^{
            CGDisplayRegisterReconfigurationCallback(displaysChanged, NULL);
            // Changes before this point went unnoticed, so make callers enumerate again.
            // Waiting here with dispatch_sync could deadlock: the main thread may be joining the cursor thread.
            atomic_fetch_add(&gDisplayGeneration, 1);
        });
    });
    return atomic_load(&gDisplayGeneration);
}

int gg_cursor_position(double *x, double *y, int *visible) {
    CGEventRef ev = CGEventCreate(NULL);
    if (!ev) return 0;
    CGPoint pt = CGEventGetLocation(ev);
    CFRelease(ev);
    if (x) *x = pt.x;
    if (y) *y = pt.y;
    if (visible) *visible = CGCursorIsVisible() ? 1 : 0;
    return 1;
}

int gg_cursor_main_alive(int timeout_ms) {
    if ([NSThread isMainThread]) return 1;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    dispatch_async(dispatch_get_main_queue(), ^{
        dispatch_semaphore_signal(sem);
    });
    return dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)timeout_ms * NSEC_PER_MSEC)) == 0 ? 1 : 0;
}

void gg_cursor_request_shape(GGCursorShapeCallback cb, void *ctx) {
    if (!cb) return;
    dispatch_async(dispatch_get_main_queue(), ^{
        @autoreleasepool {
            NSCursor *cursor = [NSCursor currentSystemCursor];
            NSImage *image = cursor.image;
            if (!image || image.size.width <= 0 || image.size.height <= 0) {
                cb(ctx, NULL, 0, 0, 0, 0, 0, 100);
                return;
            }
            CGFloat backing = 2.0;
            // The screen under the cursor. mainScreen is the one with keyboard focus.
            NSScreen *screen = NSScreen.mainScreen;
            NSPoint mouse = NSEvent.mouseLocation;
            for (NSScreen *candidate in NSScreen.screens) {
                if (NSMouseInRect(mouse, candidate.frame, NO)) { screen = candidate; break; }
            }
            if (screen && screen.backingScaleFactor > 0) {
                backing = MIN(2.0, MAX(1.0, screen.backingScaleFactor));
            }
            double desiredW = MAX(1.0, round(image.size.width * backing));
            double desiredH = MAX(1.0, round(image.size.height * backing));
            double cap = MIN(1.0, MIN(256.0 / desiredW, 256.0 / desiredH));
            int w = (int)MAX(1.0, MIN(256.0, floor(desiredW * cap)));
            int h = (int)MAX(1.0, MIN(256.0, floor(desiredH * cap)));
            int scalePct = (int)lround(100.0 / MAX(0.0625, cap));
            if (scalePct < 25) scalePct = 25;
            if (scalePct > 1600) scalePct = 1600;

            NSRect proposed = NSMakeRect(0, 0, image.size.width, image.size.height);
            CGImageRef cgImg = [image CGImageForProposedRect:&proposed context:nil hints:nil];
            if (!cgImg) {
                cb(ctx, NULL, 0, 0, 0, 0, 0, 100);
                return;
            }
            size_t len = (size_t)w * (size_t)h * 4;
            uint8_t *buf = calloc(len, 1);
            if (!buf) {
                cb(ctx, NULL, 0, 0, 0, 0, 0, 100);
                return;
            }
            CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
            CGContextRef gc = CGBitmapContextCreate(buf, (size_t)w, (size_t)h, 8, (size_t)w * 4, cs,
                                                    kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big);
            CGColorSpaceRelease(cs);
            if (!gc) {
                free(buf);
                cb(ctx, NULL, 0, 0, 0, 0, 0, 100);
                return;
            }
            CGContextDrawImage(gc, CGRectMake(0, 0, w, h), cgImg);
            CGContextRelease(gc);
            // Unpremultiply RGB to match stream_proto::CursorShape contract.
            for (size_t i = 0; i < len; i += 4) {
                uint8_t a = buf[i + 3];
                if (a > 0 && a < 255) {
                    uint32_t r = ((uint32_t)buf[i] * 255u + a / 2u) / a;
                    uint32_t g = ((uint32_t)buf[i + 1] * 255u + a / 2u) / a;
                    uint32_t b = ((uint32_t)buf[i + 2] * 255u + a / 2u) / a;
                    buf[i] = r > 255 ? 255 : (uint8_t)r;
                    buf[i + 1] = g > 255 ? 255 : (uint8_t)g;
                    buf[i + 2] = b > 255 ? 255 : (uint8_t)b;
                } else if (a == 0) {
                    buf[i] = buf[i + 1] = buf[i + 2] = 0;
                }
            }
            NSPoint hot = cursor.hotSpot;
            int hotX = (int)lround(hot.x * w / image.size.width);
            int hotY = (int)lround(hot.y * h / image.size.height);
            if (hotX < 0) hotX = 0;
            if (hotX >= w) hotX = w - 1;
            if (hotY < 0) hotY = 0;
            if (hotY >= h) hotY = h - 1;
            cb(ctx, buf, len, w, h, hotX, hotY, scalePct);
            free(buf);
        }
    });
}
