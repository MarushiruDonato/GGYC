// AppKit owns the status bar. All calls, including actions, run on the main thread.
// Do not enter the GPUI window delegate synchronously from NSMenu or windowShouldClose:.
#import <Cocoa/Cocoa.h>

typedef void (*GGMenuAction)(int);

@interface GGStatusItem : NSObject
@property(nonatomic, strong) NSStatusItem *item;
@property(nonatomic, weak) NSWindow *window;
@property(nonatomic, strong) NSMenuItem *status;
@property(nonatomic, strong) NSMenuItem *input;
@property(nonatomic, strong) NSMenuItem *toggle;
@property(nonatomic, strong) NSMenuItem *audio;
@property(nonatomic, strong) NSMenuItem *disconnect;
@property(nonatomic) GGMenuAction callback;
@end

@implementation GGStatusItem
- (void)performAction:(NSMenuItem *)sender {
    if (self.callback) self.callback((int)sender.tag);
}

- (NSMenuItem *)add:(NSString *)title tag:(NSInteger)tag {
    NSMenuItem *entry = [[NSMenuItem alloc] initWithTitle:title
        action:tag ? @selector(performAction:) : NULL keyEquivalent:@""];
    entry.tag = tag;
    entry.target = self;
    entry.enabled = tag != 0;
    [self.item.menu addItem:entry];
    return entry;
}
@end

static GGStatusItem *tray;

int gg_status_start(const void *png, size_t length, GGMenuAction callback) {
    if (![NSThread isMainThread] || tray || !NSApp) return 0;
    NSImage *image = [[NSImage alloc] initWithData:[NSData dataWithBytes:png length:length]];
    if (!image) return 0;
    image.size = NSMakeSize(21, 18);
    image.template = YES;
    NSStatusItem *item = [NSStatusBar.systemStatusBar statusItemWithLength:NSVariableStatusItemLength];
    if (!item.button) {
        if (item) [NSStatusBar.systemStatusBar removeStatusItem:item];
        return 0;
    }
    tray = [GGStatusItem new];
    tray.callback = callback;
    tray.item = item;
    item.button.image = image;
    item.button.accessibilityLabel = @"GG远程";
    item.menu = [[NSMenu alloc] initWithTitle:@"GG远程"];
    item.menu.autoenablesItems = NO;
    tray.status = [tray add:@"GG远程" tag:0];
    tray.input = [tray add:@"键鼠" tag:0];
    [item.menu addItem:NSMenuItem.separatorItem];
    [tray add:@"显示主窗口" tag:1];
    [tray add:@"本机与权限…" tag:2];
    [item.menu addItem:NSMenuItem.separatorItem];
    tray.toggle = [tray add:@"开启键鼠控制…" tag:3];
    [tray add:@"辅助功能设置…" tag:4];
    tray.audio = [tray add:@"共享系统声音" tag:8];
    tray.disconnect = [tray add:@"断开当前连接" tag:5];
    tray.disconnect.enabled = NO;
    [item.menu addItem:NSMenuItem.separatorItem];
    [tray add:@"退出 GG远程" tag:6];
    return 1;
}

void gg_status_update(const char *status, const char *input, const char *toggle, int enable, int connected, int audio) {
    if (!tray) return;
    tray.status.title = [@"GG远程 · " stringByAppendingString:@(status)];
    tray.input.title = @(input);
    tray.toggle.title = @(toggle);
    tray.toggle.tag = enable ? 3 : 7;
    tray.audio.tag = audio ? 9 : 8;
    tray.audio.state = audio ? NSControlStateValueOn : NSControlStateValueOff;
    tray.disconnect.enabled = connected != 0;
    tray.item.button.toolTip = [NSString stringWithFormat:@"%@\n%@", tray.status.title, tray.input.title];
    tray.item.button.accessibilityValue = tray.item.button.toolTip;
    // Show an indicator even with the main window closed.
    tray.item.button.title = connected ? @" •" : @"";
    tray.item.button.imagePosition = connected ? NSImageLeft : NSImageOnly;
}

void gg_status_bind(void *view) {
    tray.window = [(__bridge NSView *)view window];
}

int gg_status_visible(void) {
    NSWindow *window = tray.window;
    return !window || (window.visible && !window.miniaturized);
}

int gg_status_available(void) {
    return tray.item.visible && tray.window != nil;
}

int gg_status_hide(void) {
    if (!gg_status_available()) return 0;
    dispatch_async(dispatch_get_main_queue(), ^{
        [tray.window orderOut:nil];
    });
    return 1;
}

void gg_status_show(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        NSWindow *window = tray.window;
        if (!window) return;
        [NSApp unhide:nil];
        if (window.miniaturized) [window deminiaturize:nil];
        [window makeKeyAndOrderFront:nil];
        if (@available(macOS 14.0, *)) [NSApp activate];
        else [NSApp activateIgnoringOtherApps:YES];
    });
}

void gg_status_stop(void) {
    if (!tray) return;
    tray.callback = NULL;
    tray.item.menu = nil;
    [NSStatusBar.systemStatusBar removeStatusItem:tray.item];
    tray = nil;
}
