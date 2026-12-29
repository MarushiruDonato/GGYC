// AppKit 主线程负责会话交互。浮层和 Metal 视图平级，菜单和统计刷新不进入视频渲染循环。
#import "GGSessionView.h"

static NSColor *rgb(unsigned color) {
    return [NSColor colorWithSRGBRed:(color >> 16) / 255.0 green:((color >> 8) & 255) / 255.0
                                blue:(color & 255) / 255.0 alpha:1];
}
static NSTextField *label(NSString *text, CGFloat size, CGFloat weight, unsigned color) {
    NSTextField *l = [NSTextField labelWithString:text];
    l.font = [NSFont systemFontOfSize:size weight:weight];
    l.textColor = rgb(color);
    l.lineBreakMode = NSLineBreakByTruncatingTail;
    return l;
}
static void rounded(NSView *v, CGFloat radius, NSColor *background) {
    v.wantsLayer = YES;
    v.layer.cornerRadius = radius;
    v.layer.backgroundColor = background.CGColor;
}

// 详细角标：6 行文字加一条走势线。精简角标：一行。
static const CGFloat StatsWidth = 180, StatsHeight = 116, StatsCompactWidth = 236, StatsCompactHeight = 28;

// 只负责显示。鼠标交给后面的远程画面。
@interface GGStatsView : NSView
@property(nonatomic) NSDictionary *hud;
@property(nonatomic) NSInteger mode;
@end

@implementation GGStatsView
- (NSView *)hitTest:(NSPoint)point { return nil; }
- (BOOL)isFlipped { return YES; }
- (void)drawRect:(NSRect)dirty {
    NSDictionary *h = self.hud;
    if (!h) return;
    CGFloat w = self.bounds.size.width;
    [[NSColor colorWithWhite:0 alpha:0.80] setFill];
    [[NSBezierPath bezierPathWithRoundedRect:self.bounds xRadius:9 yRadius:9] fill];
    NSString *route = h[@"route"];
    NSColor *tint = rgb([route isEqual:@"LAN"] ? 0x34d399 : [route isEqual:@"P2P"] ? 0x60a5fa : 0xc4b5fd);
    [tint setFill];
    [[NSBezierPath bezierPathWithOvalInRect:self.mode == 1 ? NSMakeRect(10,11,6,6) : NSMakeRect(8,10,6,6)] fill];
    NSDictionary *head = @{NSFontAttributeName:[NSFont monospacedDigitSystemFontOfSize:11 weight:NSFontWeightSemibold],
                           NSForegroundColorAttributeName:NSColor.whiteColor};
    NSString *headline = h[self.mode == 1 ? @"compact" : @"heading"];
    if (self.mode == 1) {
        [headline drawInRect:NSMakeRect(22,7,w-26,16) withAttributes:head];
        return;
    }
    [headline drawInRect:NSMakeRect(20,6,w-24,16) withAttributes:head];
    NSDictionary *body = @{NSFontAttributeName:[NSFont monospacedDigitSystemFontOfSize:11 weight:NSFontWeightRegular],
                           NSForegroundColorAttributeName:NSColor.whiteColor};
    CGFloat y = 21;
    for (NSArray *row in h[@"rows"]) {
        NSString *value = row[1];
        CGFloat x = w - 8 - [value sizeWithAttributes:body].width;
        [row[0] drawInRect:NSMakeRect(8,y,MAX(0,x-10),16) withAttributes:body];
        [value drawAtPoint:NSMakePoint(x,y) withAttributes:body];
        y += 15;
    }
    CGFloat peak = 1;
    for (NSArray *point in h[@"history"]) {
        if (point[1] != NSNull.null) peak = MAX(peak,[point[1] doubleValue]);
    }
    NSBezierPath *line = [NSBezierPath bezierPath];
    BOOL first = YES;
    for (NSArray *point in h[@"history"]) {
        if (point[1] == NSNull.null || [point[0] doubleValue] > 30) { first = YES; continue; }
        NSPoint pt = NSMakePoint(w-8-(w-16)*[point[0] doubleValue]/30.,110-12*[point[1] doubleValue]/peak);
        if (first) [line moveToPoint:pt]; else [line lineToPoint:pt];
        first = NO;
    }
    [tint setStroke];
    line.lineWidth = 1.25;
    [line stroke];
}
@end

// 让按钮悬停、按住工具条及拖动把手都不向远端发送按键。
@interface GGButton : NSButton
@property(nonatomic) NSColor *normal;
@property(nonatomic) NSTrackingArea *hover;
@end
@implementation GGButton
- (BOOL)acceptsFirstResponder { return NO; }
- (void)resetCursorRects { [self addCursorRect:self.bounds cursor:NSCursor.pointingHandCursor]; }
- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    if (_hover) [self removeTrackingArea:_hover];
    _hover = [[NSTrackingArea alloc] initWithRect:NSZeroRect options:NSTrackingMouseEnteredAndExited |
              NSTrackingActiveInKeyWindow | NSTrackingInVisibleRect owner:self userInfo:nil];
    [self addTrackingArea:_hover];
}
- (void)mouseEntered:(NSEvent *)event {
    if (self.enabled)
        self.layer.backgroundColor = [self.normal blendedColorWithFraction:0.13 ofColor:rgb(0x475569)].CGColor;
}
- (void)mouseExited:(NSEvent *)event { self.layer.backgroundColor = self.normal.CGColor; }
@end

static GGButton *button(NSString *title, NSString *icon, id owner, SEL selector) {
    GGButton *b = [GGButton buttonWithTitle:title target:owner action:selector];
    b.bordered = NO;
    b.focusRingType = NSFocusRingTypeNone;
    b.font = [NSFont systemFontOfSize:12 weight:NSFontWeightMedium];
    b.contentTintColor = rgb(0x27272a);
    b.normal = NSColor.clearColor;
    rounded(b, 14, b.normal);
    if (icon) {
        b.image = [[NSImage imageWithSystemSymbolName:icon accessibilityDescription:title]
                   imageWithSymbolConfiguration:[NSImageSymbolConfiguration configurationWithPointSize:14 weight:NSFontWeightMedium]];
        b.imagePosition = NSImageLeading;
    }
    b.toolTip = title;
    [b setAccessibilityLabel:title];
    return b;
}

@interface GGHandle : NSView
@property(nonatomic, copy) void (^moved)(CGFloat,BOOL);
@property(nonatomic, copy) void (^clicked)(void);
@end
@implementation GGHandle {
    NSPoint start;
    BOOL dragged;
}
- (void)resetCursorRects { [self addCursorRect:self.bounds cursor:NSCursor.openHandCursor]; }
- (void)drawRect:(NSRect)rect {
    [rgb(0xf8fafc) setFill];
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(0,-20,40,40)] fill];
    [rgb(0x64748b) setStroke];
    NSBezierPath *p = [NSBezierPath bezierPath];
    p.lineWidth = 2;
    [p moveToPoint:NSMakePoint(15,7)]; [p lineToPoint:NSMakePoint(20,11)]; [p lineToPoint:NSMakePoint(25,7)];
    [p stroke];
}
- (BOOL)isFlipped { return YES; }
- (void)mouseDown:(NSEvent *)event { start = event.locationInWindow; dragged = NO; }
- (void)mouseDragged:(NSEvent *)event {
    if (fabs(event.locationInWindow.x - start.x) > 3) dragged = YES;
    if (dragged) self.moved(event.locationInWindow.x, NO);
}
- (void)mouseUp:(NSEvent *)event {
    if (dragged) self.moved(event.locationInWindow.x, YES); else self.clicked();
}
@end

@interface GGToolbar : NSVisualEffectView
@end
@implementation GGToolbar
- (void)resetCursorRects { [self addCursorRect:self.bounds cursor:NSCursor.arrowCursor]; }
- (void)mouseDown:(NSEvent *)event {}
- (void)rightMouseDown:(NSEvent *)event {}
@end

// 仅观看时跟随远端热点绘制的光标容器：自动按源屏幕区域裁剪，不拦截鼠标事件。
@interface GGViewCursorHost : NSView
@end
@implementation GGViewCursorHost
- (NSView *)hitTest:(NSPoint)point { return nil; }
@end

enum { ScreenButton, ControlButton, QualityButton, InfoButton, AudioButton, KeysButton,
       FilesButton, FullscreenButton, PinButton, DisconnectButton };

@implementation GGSessionView {
    NSView *video, *page;
    GGViewCursorHost *cursorHost;
    NSImageView *cursorImageView;
    NSBitmapImageRep *cursorRep, *cachedCursorRep;
    NSImage *cachedCursorImage;
    NSSize cachedCursorSize;
    int cursorHotX, cursorHotY, cursorSrcW;
    BOOL cursorHidden, hasCursorPos;
    uint32_t cursorPosX, cursorPosY, cursorMonitorW, cursorMonitorH;
    NSString *device;
    GGStatsView *badge;
    GGToolbar *bar;
    GGHandle *handle;
    NSArray<GGButton *> *tools;
    NSTextField *deviceLabel;
    NSView *routeDot, *divider;
    NSArray<GGButton *> *screens;
    GGButton *suggest;
    NSDictionary *hud, *stage;
    NSTimer *timer;
    BOOL useHandle, pinned, showing, menuOpen, audio, wasLimited, fileTransfer;
    CGFloat center;
    NSTimeInterval hoverSince, leaveSince, peekUntil, quietUntil, suggestUntil, lastBadge;
    NSArray *offer;
    NSMenu *activeMenu;
    NSView *card;
    NSTextField *cardBrand, *cardHeading;
    NSArray<NSView *> *cardTracks;       // 连接进度的四段横条，其他页面为空
    NSArray<NSTextField *> *cardSteps;
    NSScrollView *cardScroll;
    NSArray<GGButton *> *cardButtons;    // 从右往左排
}

- (instancetype)initWithVideo:(NSView *)surface name:(NSString *)name {
    if (!(self = [super initWithFrame:surface.frame])) return nil;
    device = [name copy];
    self.appearance = [NSAppearance appearanceNamed:NSAppearanceNameAqua];
    self.wantsLayer = YES;
    video = surface;
    video.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    [self addSubview:video];
    cursorHost = [GGViewCursorHost new];
    cursorHost.wantsLayer = YES;
    cursorHost.layer.masksToBounds = YES;
    cursorHost.hidden = YES;
    cursorImageView = [NSImageView new];
    cursorImageView.imageScaling = NSImageScaleAxesIndependently;
    [cursorHost addSubview:cursorImageView];
    [self addSubview:cursorHost];
    badge = [GGStatsView new];
    badge.mode = 2;
    badge.hidden = YES;
    [self addSubview:badge];
    bar = [GGToolbar new];
    bar.material = NSVisualEffectMaterialPopover;
    bar.blendingMode = NSVisualEffectBlendingModeWithinWindow;
    bar.state = NSVisualEffectStateActive;
    rounded(bar,22,[NSColor colorWithWhite:1 alpha:0.94]);
    bar.layer.masksToBounds = YES;
    bar.layer.borderWidth = 1;
    bar.layer.borderColor = [NSColor colorWithWhite:0 alpha:0.09].CGColor;
    bar.hidden = YES;
    [self addSubview:bar];
    deviceLabel = label(name,12,NSFontWeightSemibold,0x18181b);
    [bar addSubview:deviceLabel];
    routeDot = [NSView new];
    rounded(routeDot,5,rgb(0x10b981));
    [bar addSubview:routeDot];
    divider = [NSView new];
    rounded(divider,0,rgb(0xe2e8f0));
    [bar addSubview:divider];
    NSArray *names = @[@"屏幕 ▾",@"控制中",@"画质 ▾",@"信息 ▾",@"声音",@"按键 ▾",@"文件",@"全屏",@"固定",@"断开"];
    NSArray *icons = @[@"display",@"cursorarrow",@"slider.horizontal.3",@"chart.xyaxis.line",
                       @"speaker.wave.2",@"keyboard",@"arrow.left.arrow.right",
                       @"arrow.up.left.and.arrow.down.right",@"pin",@"power"];
    NSMutableArray *list = [NSMutableArray array];
    for (NSUInteger i=0; i<names.count; ++i) {
        GGButton *b = button(names[i],icons[i],self,@selector(tool:));
        b.tag = i;
        if (i == FilesButton) b.hidden = YES;
        [bar addSubview:b];
        [list addObject:b];
    }
    tools = list;
    suggest = button(@"",nil,self,@selector(lower:));
    suggest.hidden = YES;
    suggest.normal = rgb(0xfef3c7);
    suggest.layer.backgroundColor = suggest.normal.CGColor;
    suggest.contentTintColor = rgb(0x92400e);
    [bar addSubview:suggest];
    center = 0.5;
    handle = [GGHandle new];
    handle.hidden = YES;
    handle.toolTip = @"点击展开工具条，左右拖动调整位置";
    __weak GGSessionView *weak = self;
    handle.moved = ^(CGFloat x, BOOL save) {
        GGSessionView *v = weak;
        if (!v) return;
        CGFloat w = MAX(40,v.bounds.size.width);
        v->center = MIN(w-20,MAX(20,x))/w;
        v.needsLayout = YES;
        if (save) [v action:GGCenter value:(int)lround(v->center*10000)];
    };
    handle.clicked = ^{ [weak peek:2.5]; };
    [self addSubview:handle];
    page = [NSView new];
    rounded(page,0,rgb(0xf1f5f9));
    [self addSubview:page];
    return self;
}

- (void)invalidate {
    [timer invalidate]; timer = nil;
    [activeMenu cancelTracking];
    self.delegate = nil;
}
- (void)dealloc { [timer invalidate]; }
- (void)action:(GGAction)kind value:(int)n {
    [self.delegate pushMenuAction:(GgycMenuAction){kind,n}];
}

- (void)layout {
    [super layout];
    CGFloat w = self.bounds.size.width, h = self.bounds.size.height;
    page.frame = self.bounds;
    if (card && !page.hidden) [self layoutCard];
    BOOL showFiles = fileTransfer;
    NSInteger visibleCount = showFiles ? 10 : 9;
    tools[FilesButton].hidden = !showFiles;
    CGFloat bw = MIN(showFiles ? 928 : 860,MAX(1,w-16));
    CGFloat x = MAX(8,MIN(w-bw-8,round(w*(useHandle ? center : 0.5)-bw/2)));
    bar.frame = NSMakeRect(x,h-(showing ? 54 : -2),bw,44);
    handle.frame = NSMakeRect(MAX(0,MIN(w-40,round(w*center)-20)),h-20,40,20);
    // 宽窗口与 Windows 一样直接列出屏幕。空间不足时收进菜单，再缩成图标。
    const CGFloat widths[] = {64,66,62,60,54,60,54,66,56,58};
    BOOL compact = bw < (showFiles ? 698 : 638) || (offer && bw < (showFiles ? 798 : 738));
    CGFloat gap = compact ? 3 : 6;
    CGFloat slot = MIN(43,floor((bw-(offer ? 165 : 36))/visibleCount)-gap);
    CGFloat right = bw-12;
    for (GGButton *b in tools.reverseObjectEnumerator) {
        if (b.tag == ScreenButton || b.hidden) continue;
        b.imagePosition = compact ? NSImageOnly : NSNoImage;
        right -= compact ? slot : widths[b.tag];
        b.frame = NSMakeRect(right,8,compact ? slot : widths[b.tag],28);
        right -= gap;
    }
    BOOL inlineScreens = !compact && screens.count && [hud[@"monitors"] count]<=4 && right >= 50+58*screens.count;
    CGFloat screenWidth = inlineScreens ? 58*screens.count : compact ? slot : widths[ScreenButton];
    CGFloat left = right-screenWidth;
    suggest.hidden = !offer;
    routeDot.hidden = offer && right < 180;
    routeDot.frame = NSMakeRect(15,17,10,10);
    if (offer) suggest.frame = NSMakeRect(routeDot.hidden ? 9 : 32,8,MIN(158,right-(routeDot.hidden ? 9 : 32)),28);
    deviceLabel.hidden = offer || left < 102;
    deviceLabel.frame = NSMakeRect(32,13,MAX(1,left-53),18);
    divider.hidden = offer || left < 45;
    divider.frame = NSMakeRect(left-11,12,1,20);
    GGButton *screen = tools[ScreenButton];
    screen.hidden = offer || inlineScreens;
    screen.imagePosition = compact ? NSImageOnly : NSNoImage;
    screen.frame = NSMakeRect(left,8,screenWidth,28);
    for (GGButton *b in screens) {
        b.hidden = offer || !inlineScreens;
        b.frame = NSMakeRect(left,8,52,28);
        left += 58;
    }
    CGFloat vw=w, vh=h;
    if (_videoSize.width > 0 && _videoSize.height > 0) {
        CGFloat scale = MIN(w/_videoSize.width,h/_videoSize.height);
        vw = _videoSize.width*scale; vh = _videoSize.height*scale;
    }
    CGFloat sw = badge.mode == 1 ? StatsCompactWidth : StatsWidth, sh = badge.mode == 1 ? StatsCompactHeight : StatsHeight;
    // 固定在窗口右下角，不跟着画面走。画面铺到窗口底部时，那里是对方的时钟和通知区，往上让出画面高的 6%；
    // 角标整个在黑边里就挡不到，直接贴底。
    CGFloat sx = MAX(0,w-sw-12), sy = 8, below = (h-vh)/2;
    if (sx < (w+vw)/2 && sy+sh > below) sy = MAX(sy,below+vh*0.06+8);
    badge.frame = NSMakeRect(round(sx),round(MAX(0,MIN(sy,h-sh))),sw,sh);
    [self updateViewCursor];
}
- (void)setVideoSize:(NSSize)size { _videoSize = size; self.needsLayout = YES; }
- (void)updateViewCursor {
    if (!_streaming || _control || cursorHidden || !hasCursorPos || !cursorRep ||
        cursorMonitorW == 0 || cursorMonitorH == 0 ||
        cursorPosX >= cursorMonitorW || cursorPosY >= cursorMonitorH) {
        cursorHost.hidden = YES;
        return;
    }
    CGFloat w = self.bounds.size.width, h = self.bounds.size.height;
    if (w < 1 || h < 1) {
        cursorHost.hidden = YES;
        return;
    }
    CGFloat vw = w, vh = h;
    if (_videoSize.width > 0 && _videoSize.height > 0) {
        CGFloat vs = MIN(w / _videoSize.width, h / _videoSize.height);
        vw = _videoSize.width * vs;
        vh = _videoSize.height * vs;
    }
    CGFloat vx = (w - vw) * 0.5, vy = (h - vh) * 0.5;
    CGFloat ds = MIN(vw / cursorMonitorW, vh / cursorMonitorH);
    CGFloat dw = cursorMonitorW * ds, dh = cursorMonitorH * ds;
    if (dw < 1 || dh < 1) {
        cursorHost.hidden = YES;
        return;
    }
    cursorHost.frame = NSMakeRect(vx + (vw - dw) * 0.5, vy + (vh - dh) * 0.5, dw, dh);
    double scale = cursorSrcW > 0 ? dw / cursorSrcW : ds;
    scale = MIN(2.0, MAX(0.15, scale));
    CGFloat imgW = MIN(256.0, MAX(1.0, round(cursorRep.pixelsWide * scale)));
    CGFloat imgH = MIN(256.0, MAX(1.0, round(cursorRep.pixelsHigh * scale)));
    if (cachedCursorRep != cursorRep || fabs(cachedCursorSize.width - imgW) > 0.5 ||
        fabs(cachedCursorSize.height - imgH) > 0.5) {
        NSBitmapImageRep *rep = [cursorRep copy];
        rep.size = NSMakeSize(imgW, imgH);
        NSImage *img = [[NSImage alloc] initWithSize:NSMakeSize(imgW, imgH)];
        [img addRepresentation:rep];
        cachedCursorRep = cursorRep;
        cachedCursorSize = NSMakeSize(imgW, imgH);
        cachedCursorImage = img;
        cursorImageView.image = img;
    }
    double sx = imgW / MAX(1, cursorRep.pixelsWide);
    double sy = imgH / MAX(1, cursorRep.pixelsHigh);
    CGFloat px = cursorPosX * ds;
    CGFloat py = cursorPosY * ds;
    CGFloat hx = cursorHotX * sx;
    CGFloat hy = cursorHotY * sy;
    cursorImageView.frame = NSMakeRect(round(px - hx), round(dh - (py - hy) - imgH), imgW, imgH);
    cursorHost.hidden = NO;
}
- (void)setRemoteCursor:(NSBitmapImageRep *)rep hotX:(int)hotX hotY:(int)hotY sourceWidth:(int)srcW {
    cursorRep = rep;
    cursorHotX = hotX;
    cursorHotY = hotY;
    cursorSrcW = srcW;
    cachedCursorRep = nil;
    cachedCursorImage = nil;
    [self updateViewCursor];
}
- (void)setRemoteCursorVisible:(BOOL)visible {
    cursorHidden = !visible;
    [self updateViewCursor];
}
- (void)setRemoteCursorPositionVisible:(BOOL)visible x:(uint32_t)x y:(uint32_t)y
                           sourceWidth:(uint32_t)sw sourceHeight:(uint32_t)sh {
    hasCursorPos = visible;
    cursorPosX = x;
    cursorPosY = y;
    cursorMonitorW = sw;
    cursorMonitorH = sh;
    [self updateViewCursor];
}
- (BOOL)overControls:(NSPoint)p {
    return !_streaming || (!bar.hidden && NSPointInRect(p,bar.frame)) || (!handle.hidden && NSPointInRect(p,handle.frame));
}
- (void)setVisible:(BOOL)visible {
    if (showing == visible) return;
    showing = visible;
    handle.hidden = !useHandle || visible;
    if (visible) bar.hidden = NO;
    CGFloat y = self.bounds.size.height - (visible ? 54 : -2);
    [NSAnimationContext runAnimationGroup:^(NSAnimationContext *ctx) {
        ctx.duration = NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion ? 0 : 0.16;
        [[self->bar animator] setFrameOrigin:NSMakePoint(self->bar.frame.origin.x, y)];
    } completionHandler:^{
        if (!self->showing) self->bar.hidden = YES;
    }];
}
- (void)peek:(double)seconds {
    peekUntil = NSProcessInfo.processInfo.systemUptime + seconds;
    [self setVisible:YES];
}
- (void)togglePin {
    if (!_streaming) return;
    pinned = !pinned;
    [self peek:1];
    [self refreshTools];
}
- (void)tick {
    if (!_streaming || menuOpen || self.window.isMiniaturized) return;
    NSTimeInterval now = NSProcessInfo.processInfo.systemUptime;
    if (offer && now >= suggestUntil) { offer = nil; self.needsLayout = YES; }
    if (pinned || now < peekUntil) { leaveSince = 0; return; }
    NSPoint p = [self convertPoint:self.window.mouseLocationOutsideOfEventStream fromView:nil];
    CGFloat w = self.bounds.size.width, dy = self.bounds.size.height - p.y;
    BOOL inside = self.window.isKeyWindow && dy>=0 && dy<=(showing ? 72 : 18) &&
        (showing ? (p.x >= NSMinX(bar.frame) && p.x <= NSMaxX(bar.frame)) : (p.x >= w/3 && p.x <= 2*w/3));
    if (inside) {
        leaveSince = 0;
        if (!hoverSince) hoverSince = now;
        if (!showing && !useHandle && now-hoverSince >= 0.15) [self setVisible:YES];
    } else {
        hoverSince = 0;
        if (!leaveSince) leaveSince = now;
        if (showing && now-leaveSince >= 0.45) [self setVisible:NO];
    }
}

- (void)style:(GGButton *)b foreground:(unsigned)fg background:(unsigned)bg {
    b.normal = bg ? rgb(bg) : NSColor.clearColor;
    b.layer.backgroundColor = b.normal.CGColor;
    b.contentTintColor = rgb(fg);
    b.attributedTitle = [[NSAttributedString alloc] initWithString:b.title
        attributes:@{NSForegroundColorAttributeName:rgb(fg),NSFontAttributeName:b.font}];
    [b setAccessibilityLabel:b.title];
}
- (void)selectScreen:(GGButton *)sender {
    if (_streaming) [self action:GGMonitor value:(int)sender.tag];
}
- (void)refreshScreens {
    for (GGButton *b in screens) [b removeFromSuperview];
    NSMutableArray *list = [NSMutableArray array];
    int current = [hud[@"monitor"] intValue];
    for (NSDictionary *d in hud[@"monitors"]) {
        if (list.count == 4) break;
        int n = [d[@"index"] intValue];
        GGButton *b = button([NSString stringWithFormat:@"屏 %d",n+1],nil,self,@selector(selectScreen:));
        b.tag = n;
        b.toolTip = [NSString stringWithFormat:@"%@  ·  %@ × %@",d[@"name"],d[@"width"],d[@"height"]];
        BOOL active = current < 0 ? [d[@"is_primary"] boolValue] : n == current;
        [self style:b foreground:active ? 0xffffff : 0x3f3f46 background:active ? 0x2563eb : 0];
        [bar addSubview:b];
        [list addObject:b];
    }
    screens = list;
    self.needsLayout = YES;
}
- (void)refreshTools {
    tools[ControlButton].title = _control ? @"控制中" : @"仅观看";
    tools[AudioButton].title = audio ? @"声音" : @"静音";
    tools[PinButton].title = pinned ? @"已固定" : @"固定";
    tools[FullscreenButton].title = self.window.styleMask & NSWindowStyleMaskFullScreen ? @"退出全屏" : @"全屏";
    tools[KeysButton].enabled = _control && hud != nil;
    tools[QualityButton].enabled = tools[ScreenButton].enabled = hud != nil;
    for (GGButton *b in tools) {
        BOOL warning = (b.tag == ControlButton && !_control) || (b.tag == AudioButton && !audio);
        BOOL gray = b.tag == QualityButton || (b.tag == PinButton && pinned);
        BOOL solid = b.tag == DisconnectButton || (b.tag == ControlButton && _control);
        unsigned fg = solid ? 0xffffff : warning ? 0xb45309 : !b.enabled ? 0x94a3b8 : 0x27272a;
        unsigned bg = b.tag == DisconnectButton ? 0xe11d48 : warning ? 0xfffbeb :
                      solid ? 0x2563eb : gray ? 0xf1f5f9 : 0;
        [self style:b foreground:fg background:bg];
    }
    tools[ControlButton].toolTip = _control ? @"切换为仅观看" : @"开始控制远端";
    tools[AudioButton].toolTip = audio ? @"关闭远端声音" : @"打开远端声音";
    tools[PinButton].toolTip = pinned ? @"取消固定" : @"固定工具条";
    tools[KeysButton].toolTip = _control ? @"特殊按键" : @"切换为控制中后可用";
    tools[FilesButton].toolTip = @"打开文件传输";
    tools[InfoButton].toolTip = @"状态角标";
    [self refreshTitle];
}
- (void)refreshTitle {
    if (_streaming) {
        NSString *summary = hud[@"summary"] ?: @"";
        self.window.title = [NSString stringWithFormat:@"%@  ·  %@  %@",device,_control ? @"控制中" : @"仅观看",summary];
    }
}
- (void)setControl:(BOOL)on { _control = on; [self refreshTools]; [self updateViewCursor]; }
- (void)cycleMonitor {
    NSArray *monitors = hud[@"monitors"];
    if (!_streaming || monitors.count < 2) return;
    int current = [hud[@"monitor"] intValue];
    NSUInteger idx = 0;
    for (NSUInteger i = 0; i < monitors.count; ++i) {
        NSDictionary *d = monitors[i];
        if ((current < 0 && [d[@"is_primary"] boolValue]) || [d[@"index"] intValue] == current) {
            idx = i;
            break;
        }
    }
    NSDictionary *next = monitors[(idx + 1) % monitors.count];
    [self action:GGMonitor value:[next[@"index"] intValue]];
}
- (void)selectMonitorSlot:(int)slot {
    NSArray *monitors = hud[@"monitors"];
    if (!_streaming || slot < 0 || (NSUInteger)slot >= monitors.count) return;
    [self action:GGMonitor value:[monitors[slot][@"index"] intValue]];
}
- (void)lower:(id)sender {
    if (!offer) return;
    if (offer.count >= 4 && [offer[3] boolValue]) {
        [self action:GGSetHeight value:[offer[0] intValue]];
    } else {
        [self action:GGSetFps value:[offer[1] intValue]];
    }
    offer = nil;
    self.needsLayout = YES;
}
- (void)apply:(NSDictionary *)update {
    if (update[@"handle"]) {
        useHandle = [update[@"handle"] boolValue];
        center = [update[@"center"] doubleValue];
        self.needsLayout = YES;
    }
    if (update[@"stats"]) badge.mode = [update[@"stats"] integerValue];
    if (update[@"audio"]) audio = [update[@"audio"] boolValue];
    if (update[@"fileTransfer"]) {
        fileTransfer = [update[@"fileTransfer"] boolValue];
        tools[FilesButton].hidden = !fileTransfer;
        self.needsLayout = YES;
    }
    if (update[@"stage"]) {
        _streaming = NO;
        [activeMenu cancelTracking];
        [timer invalidate]; timer = nil;
        hud = nil; badge.hud = nil;
        bar.hidden = badge.hidden = handle.hidden = YES;
        showing = wasLimited = NO;
        offer = nil;
        hasCursorPos = NO;
        cursorHost.hidden = YES;
        stage = update[@"stage"];
        [self showPage];
        [self.window invalidateCursorRectsForView:video];
    }
    if (update[@"streaming"]) {
        _streaming = YES;
        page.hidden = YES;
        stage = nil;
        handle.hidden = !useHandle;
        badge.hidden = !badge.mode || !hud;
        [self.window makeFirstResponder:video];
        [self.window invalidateCursorRectsForView:video];
        [self refreshTools];
        [self updateViewCursor];
        if (pinned || !useHandle) [self peek:2.5];
        [timer invalidate];
        __weak GGSessionView *weak = self;
        timer = [NSTimer scheduledTimerWithTimeInterval:0.05 repeats:YES block:^(NSTimer *__unused t) { [weak tick]; }];
    }
    if (update[@"hud"]) {
        NSDictionary *old = hud;
        hud = update[@"hud"];
        if (![old[@"monitors"] isEqual:hud[@"monitors"]] || ![old[@"monitor"] isEqual:hud[@"monitor"]])
            [self refreshScreens];
        NSString *route = hud[@"route"];
        routeDot.layer.backgroundColor = rgb([route isEqual:@"LAN"] ? 0x10b981 : [route isEqual:@"P2P"] ? 0x3b82f6 : 0x8b5cf6).CGColor;
        routeDot.toolTip = route;
        BOOL changed = !old || audio != [hud[@"audio"] boolValue];
        audio = [hud[@"audio"] boolValue];
        NSTimeInterval now = NSProcessInfo.processInfo.systemUptime;
        if (!badge.hud || now-lastBadge >= 0.95) {
            lastBadge = now;
            badge.hud = hud;
            badge.needsDisplay = YES;
            badge.hidden = !_streaming || !badge.mode;
        }
        BOOL limited = [hud[@"limited"] boolValue];
        if (_streaming && limited && !wasLimited && now >= quietUntil && hud[@"suggestion"] != NSNull.null) {
            offer = hud[@"suggestion"];
            suggest.title = [@"带宽不够 · 降到 " stringByAppendingString:offer[2]];
            suggestUntil = now + 10;
            quietUntil = now + 300;
            self.needsLayout = YES;
            [self peek:10];
        }
        wasLimited = _streaming && limited;
        if (changed) [self refreshTools];
        else if (_streaming && ![old[@"summary"] isEqual:hud[@"summary"]]) [self refreshTitle];
    }
}

// 所有菜单回传一次本地操作；主机名、显示器和编码器名称只用作显示文本。
- (NSMenuItem *)add:(NSMenu *)menu name:(NSString *)name checked:(BOOL)checked command:(NSArray *)cmd {
    NSMenuItem *item = [menu addItemWithTitle:name action:@selector(choose:) keyEquivalent:@""];
    item.target = self;
    item.representedObject = cmd;
    item.state = checked ? NSControlStateValueOn : NSControlStateValueOff;
    return item;
}
- (NSMenu *)submenu:(NSString *)name of:(NSMenu *)parent {
    NSMenu *child = [[NSMenu alloc] initWithTitle:name];
    NSMenuItem *item = [parent addItemWithTitle:name action:nil keyEquivalent:@""];
    item.submenu = child;
    return child;
}
- (NSMenu *)screenMenu {
    NSMenu *m = [NSMenu new];
    int monitor = [hud[@"monitor"] intValue];
    [self add:m name:@"跟随主显示器" checked:monitor == -1 command:@[@(GGMonitor),@(-1)]];
    for (NSDictionary *d in hud[@"monitors"]) {
        NSString *name = [NSString stringWithFormat:@"%@  ·  %@ × %@%@",d[@"name"],d[@"width"],d[@"height"],
                          [d[@"is_primary"] boolValue] ? @"（主屏）" : @""];
        [self add:m name:name checked:[d[@"index"] intValue]==monitor command:@[@(GGMonitor),d[@"index"]]];
    }
    return m;
}

- (NSMenu *)qualityMenu {
    NSMenu *m = [NSMenu new];
    if (!hud) return m;
    NSNumber *height = hud[@"height"], *fps = hud[@"fps"], *q = hud[@"quality"];
    BOOL follow = [hud[@"follow"] boolValue];
    NSMenuItem *display = [m addItemWithTitle:@"屏幕" action:nil keyEquivalent:@""];
    display.submenu = [self screenMenu];
    NSMenu *res = [self submenu:follow ? @"分辨率　跟随对方屏幕" :
        [NSString stringWithFormat:@"分辨率　%@p",height] of:m];
    [self add:res name:@"跟随对方屏幕" checked:follow command:@[@(GGFollow),@1]];
    for (NSArray *row in @[@[@720,@"720p　1280 × 720"],@[@1080,@"1080p　1920 × 1080"],
                           @[@1440,@"2K　2560 × 1440"],@[@2160,@"4K　3840 × 2160"]]) {
        [self add:res name:row[1] checked:!follow && [row[0] isEqual:height]
             command:@[@(GGSetHeight),row[0]]];
    }
    BOOL autoRes = [hud[@"autoRes"] boolValue];
    [res addItem:NSMenuItem.separatorItem];
    [self add:res name:@"线路太差时自动降分辨率" checked:autoRes command:@[@(GGAutoRes),@(!autoRes)]];
    NSMenu *rate = [self submenu:[NSString stringWithFormat:@"帧率　%@ fps",fps] of:m];
    for (NSNumber *n in @[@30,@60,@90,@120,@144]) {
        [self add:rate name:[n.stringValue stringByAppendingString:@" fps"] checked:[fps isEqual:n]
             command:@[@(GGSetFps),n]];
    }
    [m addItem:NSMenuItem.separatorItem];
    [self add:m name:@"标准" checked:!q.intValue command:@[@(GGSetQuality),@0]];
    [self add:m name:@"高清（1.5 倍码率）" checked:q.intValue == 1 command:@[@(GGSetQuality),@1]];
    [m addItem:NSMenuItem.separatorItem];
    NSMenu *codec = [self submenu:[hud[@"codec"] intValue] ? @"编码　HEVC" : @"编码　H.264" of:m];
    for (NSNumber *n in hud[@"codecs"]) {
        [self add:codec name:n.intValue ? @"HEVC" : @"H.264" checked:[hud[@"codec"] isEqual:n] command:@[@(GGCodec),n]];
    }
    NSArray *modes = @[@"低延迟",@"均衡",@"流畅"];
    NSUInteger index = [@[@"low",@"balanced",@"smooth"] indexOfObject:hud[@"latency"]];
    NSMenu *latency = [self submenu:[@"延迟模式　" stringByAppendingString:modes[MIN(2,index)]] of:m];
    for (NSUInteger i=0;i<modes.count;++i) {
        [self add:latency name:modes[i] checked:index==i command:@[@(GGLatency),@(i)]];
    }
    int offset = [hud[@"offset"] intValue];
    NSMenu *sound = [self submenu:[NSString stringWithFormat:@"声音偏移　%+d ms",offset] of:m];
    [self add:sound name:@"提前 5 ms" checked:NO command:@[@(GGOffset),@(MAX(-200,offset-5))]];
    [self add:sound name:@"延后 5 ms" checked:NO command:@[@(GGOffset),@(MIN(300,offset+5))]];
    [self add:sound name:@"归零" checked:!offset command:@[@(GGOffset),@0]];
    [m addItem:NSMenuItem.separatorItem];
    NSMenu *enc = [self submenu:@"主机编码器" of:m];
    [self add:enc name:@"自动" checked:hud[@"encoder"]==NSNull.null command:@[@(GGEncoder),@(-1)]];
    NSInteger i=0;
    for (NSDictionary *e in hud[@"encoders"]) {
        NSString *name = e[@"label"];
        if ([e[@"id"] isEqual:hud[@"actualEncoder"]]) name = [name stringByAppendingString:@"（使用中）"];
        [self add:enc name:name checked:[e[@"id"] isEqual:hud[@"encoder"]] command:@[@(GGEncoder),@(i++)]];
    }
    [m addItemWithTitle:@"本机解码　VideoToolbox（自动）" action:nil keyEquivalent:@""];
    NSNumber *activeLimit = hud[@"limit"];
    NSString *limitTitle = @"限制带宽（测试）";
    if (activeLimit.intValue > 0) {
        for (NSArray *item in hud[@"limits"]) {
            NSNumber *kbps = item[0] == NSNull.null ? @0 : item[0];
            if ([kbps isEqual:activeLimit]) {
                limitTitle = [NSString stringWithFormat:@"限制带宽（测试）：%@", item[1]];
                break;
            }
        }
    }
    NSMenu *limit = [self submenu:limitTitle of:m];
    for (NSArray *item in hud[@"limits"]) {
        NSNumber *kbps = item[0] == NSNull.null ? @0 : item[0];
        [self add:limit name:item[1] checked:[kbps isEqual:activeLimit] command:@[@(GGLimit),kbps]];
    }
    BOOL simQueue = [hud[@"simQueue"] boolValue];
    [limit addItem:NSMenuItem.separatorItem];
    [self add:limit name:@"超出时先排队，不直接丢包" checked:simQueue command:@[@(GGSimQueue),@(!simQueue)]];
    NSString *simLabel = [hud[@"simLinkLabel"] isKindOfClass:NSString.class] ? hud[@"simLinkLabel"] : nil;
    NSString *simTitle = simLabel ? [NSString stringWithFormat:@"模拟网络（测试）：%@", simLabel] : @"模拟网络（测试）";
    NSMenu *sim = [self submenu:simTitle of:m];
    id simPreset = hud[@"simPreset"];
    NSArray *presets = hud[@"simPresets"];
    for (NSUInteger idx = 0; idx < presets.count; ++idx) {
        BOOL checked = [simPreset isKindOfClass:NSNumber.class] && [simPreset unsignedIntegerValue] == idx;
        [self add:sim name:presets[idx] checked:checked command:@[@(GGSimPreset),@(idx)]];
    }
    [sim addItem:NSMenuItem.separatorItem];
    NSMenu *delays = [self submenu:@"增加延迟" of:sim];
    NSNumber *curDelay = hud[@"simDelay"];
    NSArray *delayList = hud[@"simDelays"];
    for (NSUInteger idx = 0; idx < delayList.count; ++idx) {
        NSArray *row = delayList[idx];
        [self add:delays name:row[1] checked:[curDelay isEqual:row[0]] command:@[@(GGSimDelay),@(idx)]];
    }
    NSMenu *losses = [self submenu:@"丢包率" of:sim];
    NSNumber *curLoss = hud[@"simLoss"];
    NSArray *lossList = hud[@"simLosses"];
    for (NSUInteger idx = 0; idx < lossList.count; ++idx) {
        NSArray *row = lossList[idx];
        [self add:losses name:row[1] checked:[curLoss isEqual:row[0]] command:@[@(GGSimLoss),@(idx)]];
    }
    return m;
}

- (NSMenu *)infoMenu {
    NSMenu *m = [NSMenu new];
    [self add:m name:@"详细（延迟分项、码率、走势）" checked:badge.mode==2 command:@[@(GGStats),@2]];
    [self add:m name:@"精简（分辨率、帧率、延迟、丢包）" checked:badge.mode==1 command:@[@(GGStats),@1]];
    [self add:m name:@"不显示" checked:badge.mode==0 command:@[@(GGStats),@0]];
    return m;
}
- (NSMenu *)keyMenu {
    NSMenu *m = [NSMenu new];
    // 内容随被控端的系统变化，由 session.rs 给出
    for (NSArray *row in hud[@"keys"]) [self add:m name:row[0] checked:NO command:@[@0,row[1]]];
    return m;
}
- (void)choose:(NSMenuItem *)sender {
    if (!_streaming) return;
    NSArray *cmd = sender.representedObject;
    int kind = [cmd[0] intValue];
    if (!kind) {
        if (_control) [self.delegate sendShortcut:cmd[1]];
        return;
    }
    int n = [cmd[1] intValue];
    if (kind == GGStats) {
        badge.mode = n;
        badge.hidden = !n;
        badge.hud = hud;
        badge.needsDisplay = self.needsLayout = YES;
    }
    [self action:kind value:n];
}

- (void)popup:(NSMenu *)menu at:(NSPoint)point {
    if (!_streaming || menuOpen) return;
    [self.delegate releaseAllInput];
    menuOpen = YES;
    activeMenu = menu;
    [menu popUpMenuPositioningItem:nil atLocation:point inView:self];
    activeMenu = nil;
    menuOpen = NO;
    leaveSince = 0;
    if (_streaming) [self.window makeFirstResponder:video];
}
- (void)showQualityAt:(NSPoint)point {
    if (!_streaming || !hud) return;
    [self popup:[self qualityMenu] at:point];
}
- (void)tool:(GGButton *)sender {
    if (!_streaming) return;
    NSPoint pt = [sender convertPoint:NSMakePoint(0,-6) toView:self];
    switch (sender.tag) {
        case ScreenButton: [self popup:[self screenMenu] at:pt]; break;
        case ControlButton: [self.delegate setControl:!_control]; break;
        case QualityButton: [self showQualityAt:pt]; break;
        case AudioButton: audio = !audio; [self action:GGAudio value:audio]; break;
        case KeysButton: if (_control) [self popup:[self keyMenu] at:pt]; break;
        case FilesButton: [self action:GGFileTransfer value:0]; break;
        case InfoButton: [self popup:[self infoMenu] at:pt]; break;
        case FullscreenButton: [self.delegate toggleFS]; break;
        case PinButton: [self togglePin]; break;
        case DisconnectButton: [self.delegate pushEvent:2]; break;
    }
    [self refreshTools];
    if (_streaming) [self.window makeFirstResponder:video];
}

- (void)pageAction:(GGButton *)sender {
    if (sender.tag == 5) {
        NSPasteboard *board = NSPasteboard.generalPasteboard;
        [board clearContents];
        NSString *message = [NSString stringWithFormat:@"%@\n%@",stage[@"reason"] ?: @"",stage[@"detail"] ?: @""];
        [board setString:message forType:NSPasteboardTypeString];
        sender.title = @"已复制";
        return;
    }
    for (NSView *v in card.subviews)
        if ([v isKindOfClass:NSButton.class]) ((NSButton *)v).enabled = NO;
    [self.delegate pushEvent:(int)sender.tag];
}
- (void)showPage {
    page.hidden = NO;
    [card removeFromSuperview];
    NSString *kind = stage[@"kind"];
    BOOL failed = [kind isEqual:@"failed"], ended = [kind isEqual:@"ended"], connecting = [kind isEqual:@"connecting"];
    NSString *title = failed ? @"连接失败" : ended ? @"被对方断开" : connecting ? @"正在连接" :
                      [kind isEqual:@"recovering"] ? @"正在恢复画面" : @"正在重新连接";
    self.window.title = [NSString stringWithFormat:@"GG远程 — %@ · %@",device,title];
    // 这里只创建内容，位置和大小都由 layoutCard 设置。
    card = [NSView new];
    rounded(card,18,NSColor.whiteColor);
    card.layer.borderColor = rgb(0xe2e8f0).CGColor;
    card.layer.borderWidth = 1;
    [page addSubview:card];
    cardBrand = label(@"GG远程",13,NSFontWeightBold,0x2563eb);
    [card addSubview:cardBrand];
    cardHeading = label([NSString stringWithFormat:@"%@  ·  %@",title,device],19,NSFontWeightSemibold,
                        failed ? 0xbe123c : 0x18181b);
    [card addSubview:cardHeading];
    NSMutableArray *tracks = [NSMutableArray array], *steps = [NSMutableArray array];
    if (connecting) {
        NSInteger current = [stage[@"step"] integerValue];
        for (int i=0;i<4;++i) {
            unsigned color = i < current ? 0x059669 : i == current ? 0x2563eb : 0x94a3b8;
            NSView *track = [NSView new];
            rounded(track,2,rgb(i>current ? 0xe2e8f0 : color));
            [card addSubview:track];
            [tracks addObject:track];
            NSTextField *step = label(stage[@"steps"][i],12,NSFontWeightMedium,color);
            [card addSubview:step];
            [steps addObject:step];
        }
    }
    cardTracks = tracks;
    cardSteps = steps;
    NSString *text = stage[@"detail"] ?: @"";
    if (failed && ![text hasPrefix:stage[@"reason"]])
        text = [NSString stringWithFormat:@"%@\n%@",stage[@"reason"],text];
    if ([kind isEqual:@"reconnecting"] || (connecting && stage[@"round"] != NSNull.null))
        text = [NSString stringWithFormat:@"第 %@ / %@ 次尝试　%@",stage[@"round"][0],stage[@"round"][1],text];
    // 先按最小卡片给一个有效尺寸，文字容器随后跟着滚动区变宽。
    cardScroll = [[NSScrollView alloc] initWithFrame:NSMakeRect(21,66,318,39)];
    cardScroll.drawsBackground = NO;
    cardScroll.hasVerticalScroller = YES;
    cardScroll.autohidesScrollers = YES;
    NSSize content = cardScroll.contentSize;
    NSTextView *detail = [[NSTextView alloc] initWithFrame:NSMakeRect(0,0,content.width,content.height)];
    detail.verticallyResizable = YES;
    detail.horizontallyResizable = NO;
    detail.maxSize = NSMakeSize(CGFLOAT_MAX,CGFLOAT_MAX);
    detail.drawsBackground = NO;
    detail.editable = NO;
    detail.selectable = failed;
    detail.font = [NSFont systemFontOfSize:13];
    detail.textColor = rgb(0x475569);
    detail.string = text;
    detail.textContainer.widthTracksTextView = YES;
    detail.autoresizingMask = NSViewWidthSizable;
    cardScroll.documentView = detail;
    [card addSubview:cardScroll];
    NSArray *actions = failed ? @[@[@"重试",@3],@[@"网络诊断",@4],@[@"复制诊断",@5],@[@"关闭",@2]] :
                       @[@[ended ? @"关闭" : @"取消",@2]];
    NSMutableArray *buttons = [NSMutableArray array];
    for (NSArray *action in actions) {
        GGButton *b = button(action[0],nil,self,@selector(pageAction:));
        b.tag = [action[1] intValue];
        [self style:b foreground:b.tag == 3 ? 0xffffff : 0x334155 background:b.tag == 3 ? 0x2563eb : 0xf1f5f9];
        [card addSubview:b];
        [buttons addObject:b];
    }
    cardButtons = buttons;
    self.needsLayout = YES;
}
// 调整窗口大小时只挪动已有内容。重建卡片会冲掉选中的文字和“已复制”，还会在 layout 里反复要求重新布局。
- (void)layoutCard {
    CGFloat w = MIN(540,MAX(360,self.bounds.size.width-32));
    CGFloat h = MIN(306,MAX(230,self.bounds.size.height-28));
    card.frame = NSMakeRect(round((self.bounds.size.width-w)/2),round((self.bounds.size.height-h)/2),w,h);
    cardBrand.frame = NSMakeRect(24,h-40,w-48,19);
    cardHeading.frame = NSMakeRect(24,h-76,w-48,28);
    CGFloat top = h-86, stepWidth = (w-48)/4;
    for (NSUInteger i=0;i<cardTracks.count;++i) {
        CGFloat left = 24+i*stepWidth;
        cardTracks[i].frame = NSMakeRect(left,top-6,stepWidth-5,4);
        cardSteps[i].frame = NSMakeRect(left,top-31,stepWidth,20);
    }
    if (cardTracks.count) top -= 39;
    cardScroll.frame = NSMakeRect(21,66,w-42,top-66);
    NSTextView *detail = cardScroll.documentView;
    detail.minSize = NSMakeSize(0,cardScroll.contentSize.height);
    [detail sizeToFit];
    CGFloat x = w-22;
    for (GGButton *b in cardButtons) {
        CGFloat width = b.tag == 4 || b.tag == 5 ? 82 : 62;
        x -= width;
        b.frame = NSMakeRect(x,18,width,34);
        x -= 6;
    }
}
@end
