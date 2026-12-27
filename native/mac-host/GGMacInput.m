#import "GGMacInput.h"
#import <CoreGraphics/CoreGraphics.h>

int gg_input_access(int request) {
    return CGPreflightPostEventAccess() || (request && CGRequestPostEventAccess());
}

static void post(CGEventRef event, uint8_t modifiers) {
    if (!event) return;
    // Bits 0..7 correspond to HID usages 0xE0..0xE7 (left/right Control,
    // Shift, Option and Command). Preserve other flags, e.g. numeric keypad.
    CGEventFlags flags = CGEventGetFlags(event);
    flags &= ~(kCGEventFlagMaskControl | kCGEventFlagMaskShift |
               kCGEventFlagMaskAlternate | kCGEventFlagMaskCommand);
    if (modifiers & 0x11) flags |= kCGEventFlagMaskControl;
    if (modifiers & 0x22) flags |= kCGEventFlagMaskShift;
    if (modifiers & 0x44) flags |= kCGEventFlagMaskAlternate;
    if (modifiers & 0x88) flags |= kCGEventFlagMaskCommand;
    CGEventSetFlags(event, flags);
    CGEventPost(kCGHIDEventTap, event);
    CFRelease(event);
}

void gg_post_key(uint16_t code, int down, int repeat, uint8_t modifiers) {
    CGEventRef event = CGEventCreateKeyboardEvent(NULL, code, down != 0);
    if (event && repeat) CGEventSetIntegerValueField(event, kCGKeyboardEventAutorepeat, 1);
    post(event, modifiers);
}

void gg_post_unicode(const uint16_t *chars, size_t len) {
    if (!chars || len == 0) return;
    // CGEventKeyboardSetUnicodeString reliably accepts up to 20 UTF-16 code units per event.
    for (size_t off = 0; off < len; off += 20) {
        size_t chunk = len - off > 20 ? 20 : len - off;
        CGEventRef down = CGEventCreateKeyboardEvent(NULL, 0, true);
        if (down) {
            CGEventSetFlags(down, 0);
            CGEventKeyboardSetUnicodeString(down, chunk, (const UniChar *)(chars + off));
            CGEventPost(kCGHIDEventTap, down);
            CFRelease(down);
        }
        CGEventRef up = CGEventCreateKeyboardEvent(NULL, 0, false);
        if (up) {
            CGEventSetFlags(up, 0);
            CGEventKeyboardSetUnicodeString(up, chunk, (const UniChar *)(chars + off));
            CGEventPost(kCGHIDEventTap, up);
            CFRelease(up);
        }
    }
}

void gg_post_mouse(double x, double y, int button, int action, int clicks, uint8_t modifiers) {
    CGEventType type;
    switch (action) {
        case 0:
            type = button < 0 ? kCGEventMouseMoved :
                   button == 0 ? kCGEventLeftMouseDragged :
                   button == 1 ? kCGEventRightMouseDragged : kCGEventOtherMouseDragged;
            break;
        case 1:
            type = button == 0 ? kCGEventLeftMouseDown :
                   button == 1 ? kCGEventRightMouseDown : kCGEventOtherMouseDown;
            break;
        case 2:
            type = button == 0 ? kCGEventLeftMouseUp :
                   button == 1 ? kCGEventRightMouseUp : kCGEventOtherMouseUp;
            break;
        default: return;
    }
    CGEventRef event = CGEventCreateMouseEvent(NULL, type, CGPointMake(x, y), button < 0 ? 0 : button);
    if (event && action != 0) CGEventSetIntegerValueField(event, kCGMouseEventClickState, clicks);
    post(event, modifiers);
}

void gg_post_scroll(double x, double y, int32_t dx, int32_t dy, uint8_t modifiers) {
    CGEventRef event = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitPixel, 2, dy, -dx);
    if (event) CGEventSetLocation(event, CGPointMake(x, y));
    post(event, modifiers);
}
