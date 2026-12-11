// Native Metal presenter for the Mac viewer (replaces glimagesink).
//
// One NSWindow + CAMetalLayer. Frames reach it from two producers, both in this process:
//   * H.264: a native pull thread on an appsink after vtdec_hw. The CVPixelBuffer (IOSurface) behind the
//     decoded GstBuffer is wrapped with CVMetalTextureCache (zero copy); fallback = upload mapped NV12.
//   * PyroWave: the native RX engine hands over the decoder's linear R8 plane textures directly
//     (pwp_submit_pw); fallback = pull I420 samples from an appsink and upload them.
// A dedicated render thread owns a one-slot mailbox: the newest frame replaces any not-yet-rendered one,
// is drawn (YCbCr -> RGB + stats overlay) and presented immediately (displaySyncEnabled = NO by default).
// Per-frame presentation times come from -[MTLDrawable addPresentedHandler:].
//
// GStreamer / GLib are NOT linked: every symbol is resolved at runtime (dlsym), like pyrowave_mac_rx.m.

#import <Cocoa/Cocoa.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreText/CoreText.h>
#import <CoreVideo/CoreVideo.h>
#import <Metal/Metal.h>
#import <QuartzCore/CAMetalLayer.h>
#import <VideoToolbox/VideoToolbox.h>

#include <dlfcn.h>
#include <mach-o/dyld.h>
#include <pthread.h>
#include <pthread/qos.h>
#include <stdatomic.h>
#include <stdint.h>
#include <string.h>
#include <time.h>

#define PWP_EXPORT __attribute__((visibility("default")))

typedef void *gpointer;

typedef struct {
    gpointer memory;
    int flags;
    uint8_t *data;
    size_t size;
    size_t maxsize;
    gpointer user_data[4];
    gpointer reserved[4];
} PwpMapInfo;

typedef struct {
    size_t type;
    int refcount;
    int lockstate;
    unsigned flags;
    gpointer copy, dispose, free;
    unsigned priv_uint;
    gpointer priv_pointer;
} PwpMiniObject;

typedef struct {
    PwpMiniObject mini;
    gpointer pool;
    uint64_t pts, dts, duration, offset, offset_end;
} PwpBuffer;

// GstVideoMeta public layout (gst/video/gstvideometa.h).
typedef struct {
    int64_t meta_flags_info[2];
    gpointer buffer;
    int flags;
    int format;
    unsigned id;
    unsigned width, height, n_planes;
    size_t offset[4];
    int stride[4];
} PwpVideoMeta;

typedef struct {
    gpointer (*gst_app_sink_try_pull_sample)(gpointer, uint64_t);
    gpointer (*gst_sample_get_buffer)(gpointer);
    gpointer (*gst_sample_get_caps)(gpointer);
    gpointer (*gst_mini_object_ref)(gpointer);
    void (*gst_mini_object_unref)(gpointer);
    gpointer (*gst_object_ref)(gpointer);
    void (*gst_object_unref)(gpointer);
    int (*gst_buffer_map)(gpointer, PwpMapInfo *, int);
    void (*gst_buffer_unmap)(gpointer, PwpMapInfo *);
    gpointer (*gst_buffer_get_meta)(gpointer, size_t);
    gpointer (*gst_buffer_get_video_meta)(gpointer);
    size_t (*g_type_from_name)(const char *);
    gpointer (*gst_caps_get_structure)(gpointer, unsigned);
    int (*gst_structure_get_int)(gpointer, const char *, int *);
    const char *(*gst_structure_get_string)(gpointer, const char *);
    int ok;
    char missing[96];
    size_t core_video_meta_api;
    gpointer (*gst_buffer_iterate_meta)(gpointer, gpointer *);
    const char *(*g_type_name)(size_t);
} PwpGst;

static PwpGst G;
static pthread_once_t g_resolve_once = PTHREAD_ONCE_INIT;
static void *g_lib_handles[24];
static int g_lib_handle_count;
static _Thread_local char g_error[512];

static void pwp_set_error(const char *msg)
{
    snprintf(g_error, sizeof(g_error), "%s", msg);
}

static uint64_t pwp_now_ns(void)
{
    // CLOCK_UPTIME_RAW == mach_absolute_time() in ns: the clock behind Python's time.monotonic_ns().
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

static void *pwp_sym(const char *name)
{
    void *p = dlsym(RTLD_DEFAULT, name);
    if (p) {
        return p;
    }
    for (int i = 0; i < g_lib_handle_count; i++) {
        p = dlsym(g_lib_handles[i], name);
        if (p) {
            return p;
        }
    }
    return NULL;
}

static void pwp_resolve_once(void)
{
    uint32_t count = _dyld_image_count();
    for (uint32_t i = 0; i < count && g_lib_handle_count < 24; i++) {
        const char *path = _dyld_get_image_name(i);
        if (!path) {
            continue;
        }
        const char *base = strrchr(path, '/');
        base = base ? base + 1 : path;
        if (strncmp(base, "libgst", 6) == 0 || strncmp(base, "libglib", 7) == 0 ||
            strncmp(base, "libgobject", 10) == 0) {
            void *h = dlopen(path, RTLD_LAZY | RTLD_NOLOAD);
            if (h) {
                g_lib_handles[g_lib_handle_count++] = h;
            }
        }
    }
#define LOAD(sym)                                                                            \
    do {                                                                                     \
        *(void **)&G.sym = pwp_sym(#sym);                                                    \
        if (!G.sym && !G.missing[0]) {                                                       \
            snprintf(G.missing, sizeof(G.missing), "%s", #sym);                              \
        }                                                                                    \
    } while (0)
    LOAD(gst_app_sink_try_pull_sample);
    LOAD(gst_sample_get_buffer);
    LOAD(gst_sample_get_caps);
    LOAD(gst_mini_object_ref);
    LOAD(gst_mini_object_unref);
    LOAD(gst_object_ref);
    LOAD(gst_object_unref);
    LOAD(gst_buffer_map);
    LOAD(gst_buffer_unmap);
    LOAD(gst_buffer_get_meta);
    LOAD(g_type_from_name);
    LOAD(gst_caps_get_structure);
    LOAD(gst_structure_get_int);
    LOAD(gst_structure_get_string);
#undef LOAD
    *(void **)&G.gst_buffer_get_video_meta = pwp_sym("gst_buffer_get_video_meta");  // optional
    *(void **)&G.gst_buffer_iterate_meta = pwp_sym("gst_buffer_iterate_meta");      // debug only
    *(void **)&G.g_type_name = pwp_sym("g_type_name");
    G.ok = G.missing[0] == '\0';
    if (G.ok) {
        G.core_video_meta_api = G.g_type_from_name("GstCoreVideoMetaAPI");  // 0 if applemedia is absent
    }
}

// ---- Public structs (mirrored in media-mac) --------------------------------------------------
enum { PWP_CODEC_NONE = 0, PWP_CODEC_H264 = 1, PWP_CODEC_PYROWAVE = 2, PWP_CODEC_HEVC = 3 };
enum { PWP_EVENT_NONE = 0, PWP_EVENT_SETTINGS = 1, PWP_EVENT_QUIT = 2 };
enum {
    GGYC_ACTION_NONE = 0,
    GGYC_ACTION_SET_PROFILE = 1,
    GGYC_ACTION_SET_MONITOR = 2,
    GGYC_ACTION_QUIT = 3,
    GGYC_ACTION_SET_CONTROL = 4  // arg1 = 1 开始控制 / 0 仅观看
};

typedef struct {
    int32_t kind;
    int32_t arg1; // height or monitor_index
    int32_t arg2; // fps
    int32_t arg3; // quality (0=standard, 1=high)
} GgycMenuAction;

// 键鼠事件回调（主线程调用）。kind: 1 = 移动 (x, y 归一化到 0..65535)，2 = 鼠标键 (键号, 按下)，
// 3 = 滚轮 (dx, dy，单位 1/120 格)，4 = 按键 (macOS 虚拟键码, 按下)，5 = 全部抬起。
typedef void (*GgycInputCallback)(void *ctx, int32_t kind, int32_t a, int32_t b);
enum { GGYC_IN_MOVE = 1, GGYC_IN_BUTTON = 2, GGYC_IN_WHEEL = 3, GGYC_IN_KEY = 4, GGYC_IN_RELEASE_ALL = 5 };

#define GGYC_MAX_MONITORS 16
typedef struct {
    int32_t index;
    int32_t width;
    int32_t height;
    int32_t is_primary;
    char name[64];
} GgycMonitorEntry;

typedef struct {
    uint64_t pts;
    uint64_t decode_done_ns;
    uint64_t submit_ns;     // command buffer committed
    uint64_t presented_ns;  // drawable presentedTime; if unavailable, the presented-handler call time (flags & 2)
    uint64_t gpu_end_ns;    // GPU finished rendering this frame
    int32_t codec;
    int32_t flags;          // 1 = uploaded (not zero-copy), 2 = presented_ns is the handler time, not presentedTime
} PwpStat;

typedef struct {
    uint64_t submitted, presented, replaced, inactive_dropped, uploaded, zero_copy, errors, no_drawable,
        no_presented_time, redraws;
    int32_t video_w, video_h, window_w, window_h;
    int32_t cv_meta_found;  // H.264: 1 = GstCoreVideoMeta reachable (zero copy), -1 = missing, 0 = unknown
    int32_t pad;
} PwpCounters;

#define PWP_STAT_RING 4096
// 解码完成记录：拉取线程从 appsink 取到解码后样本的时刻。和上屏统计分开，
// 被单槽邮箱替换掉或因没有 drawable 未上屏的帧也会计入，窗口被遮挡时也不会误判为卡顿。
#define PWP_DEC_RING 1024

// ---- Metal shaders --------------------------------------------------------------------------------
static NSString *const kShaderSource = @
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "struct U { float4 rect; float2 k; float full; float pad; };\n"
    "struct V { float4 pos [[position]]; float2 uv; };\n"
    "vertex V vs(uint vid [[vertex_id]], constant U &u [[buffer(0)]]) {\n"
    "  float2 c = float2(vid & 1, vid >> 1);\n"
    "  V o; o.pos = float4(mix(u.rect.xy, u.rect.zw, c), 0, 1);\n"
    "  o.uv = float2(c.x, 1.0 - c.y); return o; }\n"
    "inline float3 ycc(float y, float cb, float cr, constant U &u) {\n"
    "  float yy = u.full > 0.5 ? y : (y - 16.0/255.0) * (255.0/219.0);\n"
    "  float b = u.full > 0.5 ? cb - 0.5 : (cb - 0.5) * (255.0/224.0);\n"
    "  float r = u.full > 0.5 ? cr - 0.5 : (cr - 0.5) * (255.0/224.0);\n"
    "  float kr = u.k.x, kb = u.k.y;\n"
    "  float R = yy + 2.0*(1.0-kr)*r;\n"
    "  float B = yy + 2.0*(1.0-kb)*b;\n"
    "  float G = (yy - kr*R - kb*B) / (1.0-kr-kb);\n"
    "  return saturate(float3(R, G, B)); }\n"
    "constexpr sampler smp(filter::linear, address::clamp_to_edge);\n"
    "fragment float4 fs_nv12(V in [[stage_in]], constant U &u [[buffer(0)]],\n"
    "    texture2d<float> ty [[texture(0)]], texture2d<float> tc [[texture(1)]]) {\n"
    "  float y = ty.sample(smp, in.uv).r; float2 c = tc.sample(smp, in.uv).rg;\n"
    "  return float4(ycc(y, c.x, c.y, u), 1); }\n"
    "fragment float4 fs_i420(V in [[stage_in]], constant U &u [[buffer(0)]],\n"
    "    texture2d<float> ty [[texture(0)]], texture2d<float> tu [[texture(1)]], texture2d<float> tv [[texture(2)]]) {\n"
    "  float y = ty.sample(smp, in.uv).r; float cb = tu.sample(smp, in.uv).r; float cr = tv.sample(smp, in.uv).r;\n"
    "  return float4(ycc(y, cb, cr, u), 1); }\n"
    "fragment float4 fs_overlay(V in [[stage_in]], texture2d<float> t [[texture(0)]]) {\n"
    "  return t.sample(smp, in.uv); }\n";

typedef struct {
    float rect[4];
    float k[2];
    float full;
    float pad;
} PwpUniforms;

// ---- Frame ----------------------------------------------------------------------------------------
@interface PwpFrame : NSObject {
@public
    int kind;  // 0 = NV12, 1 = I420
    int width, height;
    id<MTLTexture> tex[3];
    CVMetalTextureRef cvtex[2];
    void *gstobj;  // sample / buffer reference released with the frame
    CVPixelBufferRef pixbuf;  // decoded image kept alive with the frame (native HEVC path)
    float kr, kb;
    float full;
    uint64_t pts, decode_done_ns;
    int codec, uploaded;
}
@end

@implementation PwpFrame
- (void)dealloc
{
    for (int i = 0; i < 2; i++) {
        if (cvtex[i]) {
            CFRelease(cvtex[i]);
        }
    }
    if (gstobj) {
        G.gst_mini_object_unref(gstobj);
    }
    if (pixbuf) {
        CVPixelBufferRelease(pixbuf);
    }
}
@end

// ---- Presenter ------------------------------------------------------------------------------------
@class PwpPresenter;
static PwpPresenter *g_presenter;

typedef struct {
    gpointer sink;
    int codec;
    pthread_t thread;
    int running;
    void *owner;
} PwpSource;

@interface PwpView : NSView
@property(weak) PwpPresenter *presenter;
- (double)videoWidthPoints;
@end

@interface PwpPend : NSObject {
@public
    PwpStat st;
    uint64_t presented_ns;
    int parts;
}
@end
@implementation PwpPend
@end

@interface PwpPresenter : NSObject <NSWindowDelegate> {
@public
    id<MTLDevice> device;
    id<MTLCommandQueue> queue;
    id<MTLRenderPipelineState> psNV12, psI420, psOverlay;
    CVMetalTextureCacheRef cache;
    CAMetalLayer *layer;
    NSWindow *window;
    PwpView *view;

    pthread_mutex_t lock;
    pthread_cond_t cond;
    PwpFrame *pending;
    PwpFrame *last;
    id<MTLTexture> overlay;
    int overlay_w, overlay_h;
    int redraw;
    char *snap_path;
    int stop;
    pthread_t render_thread;
    int render_started;

    _Atomic int active;
    _Atomic int events[16];
    _Atomic uint32_t ev_head, ev_tail;

    pthread_mutex_t ring_lock;
    PwpStat ring[PWP_STAT_RING];
    uint32_t ring_head, ring_count;
    uint64_t dec_pts[PWP_DEC_RING], dec_done[PWP_DEC_RING];  // 受 ring_lock 保护
    uint32_t dec_head, dec_count;
    uint64_t overlay_seen_presented;  // 上次更新 HUD 时的 c.presented

    PwpCounters c;
    PwpSource sources[2];
    int n_sources;
    int sized_once;
    _Atomic int src_stop;
    int fit_w, fit_h;
    int display_sync;
    int max_drawables;
    int force_upload;
    // H.264 拉取线程与 HEVC 解码回调线程共用 cache：创建纹理 / Flush / 计数都须持 cache_lock
    pthread_mutex_t cache_lock;
    uint64_t cache_flush_n;  // 受 cache_lock 保护

    // GGYC menu state & action queue
    int menu_height, menu_fps, menu_quality, menu_monitor;
    GgycMonitorEntry menu_monitors[GGYC_MAX_MONITORS];
    int menu_monitor_count;
    pthread_mutex_t action_lock;
    GgycMenuAction action_ring[32];
    uint32_t action_head, action_count;

    // GGYC 键鼠控制（除 control_enabled 外只在主线程读写；回调指针受 action_lock 保护）
    _Atomic int control_enabled;
    _Atomic int fs_transition;  // 全屏切换动画进行中：渲染线程暂停上屏
    GgycInputCallback input_cb;
    void *input_ctx;
    uint32_t mod_state;  // 已上报为按下的修饰键（设备相关位）
    double wheel_acc_x, wheel_acc_y;
    NSMenuItem *controlItem;
    NSCursor *blankCursor;
    NSString *baseTitle;
    id keyMonitor;

    // 远端光标（主线程）：主机下发的形状，控制时作为本地光标显示
    NSBitmapImageRep *remoteCursorRep;
    int remote_hot_x, remote_hot_y;
    int remote_src_w;        // 被串流的显示器的像素宽度
    int remote_cursor_hidden; // 主机上的应用把光标隐藏了
    NSCursor *remoteCursor;   // 按当前窗口大小缩放好的光标
    double remoteCursorScale; // remoteCursor 对应的缩放比例
}
- (NSCursor *)cursorForViewWidth:(double)videoWidthPoints;
- (void)applyCursorNow;
- (BOOL)controlling;
- (void)emitInput:(int)kind a:(int)a b:(int)b;
- (void)releaseAllInput;
- (void)setControl:(BOOL)on;
- (void)refreshControlUI;
- (void)finishPend:(PwpPend *)pend;
- (void)pushEvent:(int)ev;
- (void)pushMenuAction:(GgycMenuAction)act;
- (void)showSettingsMenuAt:(NSPoint)loc;
- (void)requestRedraw;
- (void)toggleFS;
@end

@implementation PwpView
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)wantsUpdateLayer { return YES; }
- (BOOL)acceptsFirstMouse:(NSEvent *)event { return YES; }
- (CALayer *)makeBackingLayer { return [CAMetalLayer layer]; }
- (void)syncDrawableSize
{
    PwpPresenter *p = self.presenter;
    if (!p || !p->layer) {
        return;
    }
    CGFloat scale = self.window ? self.window.backingScaleFactor : 2.0;
    CGSize sz = CGSizeMake(MAX(1, floor(self.bounds.size.width * scale)), MAX(1, floor(self.bounds.size.height * scale)));
    p->layer.contentsScale = scale;
    p->layer.drawableSize = sz;
    pthread_mutex_lock(&p->lock);
    p->c.window_w = (int)sz.width;
    p->c.window_h = (int)sz.height;
    pthread_mutex_unlock(&p->lock);
    [p requestRedraw];
}
- (void)setFrameSize:(NSSize)newSize
{
    [super setFrameSize:newSize];
    [self syncDrawableSize];
}
- (void)viewDidChangeBackingProperties
{
    [super viewDidChangeBackingProperties];
    [self syncDrawableSize];
}
- (BOOL)ggycControlling
{
    PwpPresenter *p = self.presenter;
    return p && [p controlling];
}
// 视频画面在视图里实际占的宽度（点）。
- (double)videoWidthPoints
{
    // presenter 是弱引用：先取强引用再判空，nil 上用 -> 访问实例变量会直接崩溃
    PwpPresenter *p = self.presenter;
    if (!p) {
        return self.bounds.size.width;
    }
    pthread_mutex_lock(&p->lock);
    int vw = p->c.video_w, vh = p->c.video_h;
    pthread_mutex_unlock(&p->lock);
    NSSize b = self.bounds.size;
    if (vw <= 0 || vh <= 0) {
        return b.width;
    }
    return vw * MIN(b.width / vw, b.height / vh);
}
// 控制远程电脑时，本地光标显示成主机光标的形状（主机不再把光标画进视频）。
- (void)resetCursorRects
{
    [super resetCursorRects];
    PwpPresenter *p = self.presenter;
    if (!p || ![p controlling]) {
        return;
    }
    NSCursor *cursor = [p cursorForViewWidth:[self videoWidthPoints]];
    if (cursor) {
        [self addCursorRect:self.bounds cursor:cursor];
    }
}
// 把窗口内的鼠标位置换算成视频画面内的归一化坐标并上报。clamp = NO 时，画面之外的位置不上报。
- (void)sendMove:(NSEvent *)event clamp:(BOOL)clamp
{
    PwpPresenter *p = self.presenter;
    if (!p) {
        return;
    }
    pthread_mutex_lock(&p->lock);
    int vw = p->c.video_w, vh = p->c.video_h;
    pthread_mutex_unlock(&p->lock);
    NSSize b = self.bounds.size;
    if (vw <= 0 || vh <= 0 || b.width < 1 || b.height < 1) {
        return;
    }
    NSPoint loc = [self convertPoint:event.locationInWindow fromView:nil];
    double scale = MIN(b.width / vw, b.height / vh);
    double dw = vw * scale, dh = vh * scale;
    double x = (loc.x - (b.width - dw) * 0.5) / dw;
    double y = 1.0 - (loc.y - (b.height - dh) * 0.5) / dh;  // 视图坐标原点在左下角
    if (!clamp && (x < 0 || x > 1 || y < 0 || y > 1)) {
        return;
    }
    x = MIN(1.0, MAX(0.0, x));
    y = MIN(1.0, MAX(0.0, y));
    [p emitInput:GGYC_IN_MOVE a:(int)lround(x * 65535.0) b:(int)lround(y * 65535.0)];
}
- (void)sendButton:(int)button down:(BOOL)down event:(NSEvent *)event
{
    [self sendMove:event clamp:YES];
    [self.presenter emitInput:GGYC_IN_BUTTON a:button b:down ? 1 : 0];
}
// 本地快捷键 ⌃⌥⇧ + Z / S / F / Q：切换控制、打开设置、全屏、退出。控制远程时其余按键全部转发。
- (BOOL)handleLocalChord:(NSEvent *)event
{
    NSEventModifierFlags need = NSEventModifierFlagControl | NSEventModifierFlagOption | NSEventModifierFlagShift;
    if ((event.modifierFlags & need) != need || (event.modifierFlags & NSEventModifierFlagCommand)) {
        return NO;
    }
    PwpPresenter *p = self.presenter;
    if (!p) {
        return NO;
    }
    switch (event.keyCode) {
    case 0x06:  // Z
        if (!event.isARepeat) {
            [p setControl:!atomic_load(&p->control_enabled)];
        }
        return YES;
    case 0x01:  // S
        if (!event.isARepeat) {
            [p releaseAllInput];
            [p pushEvent:PWP_EVENT_SETTINGS];
            [p showSettingsMenuAt:NSMakePoint(self.bounds.size.width * 0.5, self.bounds.size.height * 0.5)];
        }
        return YES;
    case 0x03:  // F
        if (!event.isARepeat) {
            [p releaseAllInput];
            [p toggleFS];
        }
        return YES;
    case 0x0C:  // Q
        [p releaseAllInput];
        [p pushEvent:PWP_EVENT_QUIT];
        return YES;
    default:
        return NO;
    }
}
- (void)forwardKeyDown:(NSEvent *)event
{
    PwpPresenter *p = self.presenter;
    [p emitInput:GGYC_IN_KEY a:event.keyCode b:1];
    // 按住 Command 时 AppKit 不会把普通键的 keyUp 送到视图，这里立刻补一个抬起，避免主机端卡键。
    if (event.modifierFlags & NSEventModifierFlagCommand) {
        [p emitInput:GGYC_IN_KEY a:event.keyCode b:0];
    }
}
- (BOOL)performKeyEquivalent:(NSEvent *)event
{
    if (event.type != NSEventTypeKeyDown || self.window.firstResponder != self) {
        return [super performKeyEquivalent:event];
    }
    if ([self handleLocalChord:event]) {
        return YES;
    }
    if ([self ggycControlling]) {
        [self forwardKeyDown:event];
        return YES;
    }
    return [super performKeyEquivalent:event];
}
- (void)keyDown:(NSEvent *)event
{
    if ([self handleLocalChord:event]) {
        return;
    }
    if ([self ggycControlling]) {
        [self forwardKeyDown:event];
        return;
    }
    NSString *chars = event.charactersIgnoringModifiers;
    if (chars.length == 1 && [chars.lowercaseString isEqualToString:@"s"] &&
        !(event.modifierFlags & (NSEventModifierFlagCommand | NSEventModifierFlagControl))) {
        [self.presenter pushEvent:PWP_EVENT_SETTINGS];
        [self.presenter showSettingsMenuAt:NSMakePoint(self.bounds.size.width * 0.5, self.bounds.size.height * 0.5)];
    } else if (![event isARepeat]) {
        [super keyDown:event];
    }
}
// 全屏时系统会把 Esc 当成"取消"用来退出全屏。控制远程电脑时 Esc 已经由按键监听转发给主机，这里什么都不做。
- (void)cancelOperation:(id)sender
{
    PwpPresenter *p = self.presenter;
    if (p && ![self ggycControlling] && (p->window.styleMask & NSWindowStyleMaskFullScreen)) {
        [p toggleFS];
    }
}
- (void)keyUp:(NSEvent *)event
{
    if ([self ggycControlling]) {
        [self.presenter emitInput:GGYC_IN_KEY a:event.keyCode b:0];
    } else {
        [super keyUp:event];
    }
}
- (void)flagsChanged:(NSEvent *)event
{
    PwpPresenter *p = self.presenter;
    if (!p || ![self ggycControlling]) {
        [super flagsChanged:event];
        return;
    }
    if (event.keyCode == 0x39) {  // Caps Lock：每次切换只有一个事件，当作一次敲击
        [p emitInput:GGYC_IN_KEY a:0x39 b:1];
        [p emitInput:GGYC_IN_KEY a:0x39 b:0];
        return;
    }
    // modifierFlags 低 16 位是区分左右的设备相关位（IOLLEvent.h 的 NX_DEVICE*KEYMASK）
    static const struct {
        uint32_t mask;
        int keycode;
    } mods[] = {{0x0001, 0x3B}, {0x2000, 0x3E}, {0x0002, 0x38}, {0x0004, 0x3C},
                {0x0020, 0x3A}, {0x0040, 0x3D}, {0x0008, 0x37}, {0x0010, 0x36}};
    uint32_t now = (uint32_t)event.modifierFlags & 0x207F;
    for (size_t i = 0; i < sizeof(mods) / sizeof(mods[0]); i++) {
        if ((now ^ p->mod_state) & mods[i].mask) {
            [p emitInput:GGYC_IN_KEY a:mods[i].keycode b:(now & mods[i].mask) ? 1 : 0];
        }
    }
    p->mod_state = now;
}
- (void)mouseMoved:(NSEvent *)event
{
    if ([self ggycControlling]) {
        [self sendMove:event clamp:NO];
    }
}
- (void)mouseDragged:(NSEvent *)event
{
    if ([self ggycControlling]) {
        [self sendMove:event clamp:YES];
    }
}
- (void)rightMouseDragged:(NSEvent *)event
{
    if ([self ggycControlling]) {
        [self sendMove:event clamp:YES];
    }
}
- (void)otherMouseDragged:(NSEvent *)event
{
    if ([self ggycControlling]) {
        [self sendMove:event clamp:YES];
    }
}
- (void)scrollWheel:(NSEvent *)event
{
    PwpPresenter *p = self.presenter;
    if (!p || ![self ggycControlling]) {
        [super scrollWheel:event];
        return;
    }
    // 触控板给的是像素级增量（约 40 像素折合一格），鼠标滚轮给的是行数（带系统加速，限制到每次最多 3 格）。
    double fx, fy;
    if (event.hasPreciseScrollingDeltas) {
        fx = -event.scrollingDeltaX * 3.0;
        fy = event.scrollingDeltaY * 3.0;
    } else {
        fx = -MIN(3.0, MAX(-3.0, event.scrollingDeltaX)) * 120.0;
        fy = MIN(3.0, MAX(-3.0, event.scrollingDeltaY)) * 120.0;
    }
    p->wheel_acc_x += fx;
    p->wheel_acc_y += fy;
    int dx = (int)MIN(32000.0, MAX(-32000.0, trunc(p->wheel_acc_x)));
    int dy = (int)MIN(32000.0, MAX(-32000.0, trunc(p->wheel_acc_y)));
    p->wheel_acc_x -= dx;
    p->wheel_acc_y -= dy;
    if (dx != 0 || dy != 0) {
        [p emitInput:GGYC_IN_WHEEL a:dx b:dy];
    }
}
- (void)rightMouseDown:(NSEvent *)event
{
    if ([self ggycControlling]) {
        [self sendButton:1 down:YES event:event];
        return;
    }
    [self.presenter pushEvent:PWP_EVENT_SETTINGS];
    NSPoint loc = [self convertPoint:event.locationInWindow fromView:nil];
    [self.presenter showSettingsMenuAt:loc];
}
- (void)rightMouseUp:(NSEvent *)event
{
    if ([self ggycControlling]) {
        [self sendButton:1 down:NO event:event];
    }
}
// 鼠标中键 / 侧键：buttonNumber 2 = 中键，3 = 后退，4 = 前进（与协议里的键号一致）。
- (void)otherMouseDown:(NSEvent *)event
{
    if ([self ggycControlling]) {
        if (event.buttonNumber >= 2 && event.buttonNumber <= 4) {
            [self sendButton:(int)event.buttonNumber down:YES event:event];
        }
        return;
    }
    [self.presenter pushEvent:PWP_EVENT_SETTINGS];
    NSPoint loc = [self convertPoint:event.locationInWindow fromView:nil];
    [self.presenter showSettingsMenuAt:loc];
}
- (void)otherMouseUp:(NSEvent *)event
{
    if ([self ggycControlling] && event.buttonNumber >= 2 && event.buttonNumber <= 4) {
        [self sendButton:(int)event.buttonNumber down:NO event:event];
    }
}
- (void)mouseDown:(NSEvent *)event
{
    if ([self ggycControlling]) {
        [self sendButton:0 down:YES event:event];
        return;
    }
    if (event.clickCount == 2) {
        [self.presenter toggleFS];
    }
}
- (void)mouseUp:(NSEvent *)event
{
    if ([self ggycControlling]) {
        [self sendButton:0 down:NO event:event];
    }
}
@end

static void set_qos_interactive(void)
{
    pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
}

@implementation PwpPresenter

- (void)pushEvent:(int)ev
{
    uint32_t head = atomic_load(&ev_head);
    uint32_t tail = atomic_load(&ev_tail);
    if (head - tail >= 16) {
        return;
    }
    atomic_store(&events[head % 16], ev);
    atomic_store(&ev_head, head + 1);
}

- (int)popEvent
{
    uint32_t tail = atomic_load(&ev_tail);
    if (tail == atomic_load(&ev_head)) {
        return 0;
    }
    int ev = atomic_load(&events[tail % 16]);
    atomic_store(&ev_tail, tail + 1);
    return ev;
}

- (void)finishPend:(PwpPend *)pend
{
    pthread_mutex_lock(&ring_lock);
    if (++pend->parts < 2) {
        pthread_mutex_unlock(&ring_lock);
        return;
    }
    PwpStat st = pend->st;
    if (pend->presented_ns) {
        st.presented_ns = pend->presented_ns;
    } else {
        st.presented_ns = st.gpu_end_ns;  // no presentedTime (displaySync off): GPU completion is the bound
        st.flags |= 2;
    }
    uint32_t idx = (ring_head + ring_count) % PWP_STAT_RING;
    ring[idx] = st;
    if (ring_count < PWP_STAT_RING) {
        ring_count++;
    } else {
        ring_head = (ring_head + 1) % PWP_STAT_RING;
    }
    pthread_mutex_unlock(&ring_lock);
    pthread_mutex_lock(&lock);
    c.presented++;
    if (st.flags & 2) {
        c.no_presented_time++;
    }
    pthread_mutex_unlock(&lock);
}

- (void)requestRedraw
{
    pthread_mutex_lock(&lock);
    redraw = 1;
    pthread_cond_signal(&cond);
    pthread_mutex_unlock(&lock);
}

- (void)toggleFS
{
    [window toggleFullScreen:nil];
}

// ---- 键鼠控制（主线程） ----
- (BOOL)controlling
{
    return atomic_load(&control_enabled) && window.isKeyWindow;
}

- (void)emitInput:(int)kind a:(int)a b:(int)b
{
    // 持锁调用：pwp_set_input_callback(NULL) 返回后保证不会再有回调在执行
    pthread_mutex_lock(&action_lock);
    if (input_cb) {
        input_cb(input_ctx, kind, a, b);
    }
    pthread_mutex_unlock(&action_lock);
}

- (void)releaseAllInput
{
    mod_state = 0;
    wheel_acc_x = wheel_acc_y = 0;
    [self emitInput:GGYC_IN_RELEASE_ALL a:0 b:0];
}

// 当前应该显示的光标：主机把光标藏起来时用空白光标；还没收到形状时返回 nil（用系统箭头）。
- (NSCursor *)cursorForViewWidth:(double)videoWidthPoints
{
    if (remote_cursor_hidden) {
        return blankCursor;
    }
    if (!remoteCursorRep) {
        return nil;
    }
    // 光标按"画面缩放比例"缩放，和它在视频里看起来一样大
    double scale = remote_src_w > 0 ? videoWidthPoints / remote_src_w : 0.5;
    scale = MIN(2.0, MAX(0.15, scale));
    if (remoteCursor && fabs(scale - remoteCursorScale) < 0.005) {
        return remoteCursor;
    }
    NSSize size = NSMakeSize(MAX(1.0, remoteCursorRep.pixelsWide * scale),
                             MAX(1.0, remoteCursorRep.pixelsHigh * scale));
    NSBitmapImageRep *rep = [remoteCursorRep copy];
    rep.size = size;
    NSImage *image = [[NSImage alloc] initWithSize:size];
    [image addRepresentation:rep];
    remoteCursor = [[NSCursor alloc] initWithImage:image
                                           hotSpot:NSMakePoint(remote_hot_x * scale, remote_hot_y * scale)];
    remoteCursorScale = scale;
    return remoteCursor;
}

// 形状变了但鼠标没动时，系统不会自己换光标：鼠标在画面里就立刻换上。
- (void)applyCursorNow
{
    [window invalidateCursorRectsForView:view];
    if (![self controlling]) {
        return;
    }
    NSPoint m = [view convertPoint:window.mouseLocationOutsideOfEventStream fromView:nil];
    if (NSPointInRect(m, view.bounds)) {
        NSCursor *cursor = [self cursorForViewWidth:[view videoWidthPoints]];
        [(cursor ?: [NSCursor arrowCursor]) set];
    }
}

- (void)refreshControlUI
{
    BOOL on = atomic_load(&control_enabled) != 0;
    controlItem.state = on ? NSControlStateValueOn : NSControlStateValueOff;
    window.title = [NSString stringWithFormat:@"%@ — %@", baseTitle ?: @"GGYC",
                                              on ? @"控制中（⌃⌥⇧Z 仅观看）" : @"仅观看（⌃⌥⇧Z 开始控制）"];
    [window invalidateCursorRectsForView:view];
}

- (void)setControl:(BOOL)on
{
    atomic_store(&control_enabled, on ? 1 : 0);
    [self releaseAllInput];
    [self refreshControlUI];
    // 通知会话：控制时由本地绘制光标，仅观看时让主机把光标画进视频
    [self pushMenuAction:(GgycMenuAction){GGYC_ACTION_SET_CONTROL, on ? 1 : 0, 0, 0}];
}

- (void)toggleControlAction:(id)sender
{
    [self setControl:!atomic_load(&control_enabled)];
}

// ---- 全屏保护 ----
// 全屏后不透明的 Metal 图层会被系统直接送显（不再经过合成）。实测进入全屏 8~15 秒后 WindowServer 卡死并被
// 看门狗杀掉（整个桌面会话被登出），根因见 render: 里 present_mode 的说明。
// 除了修正上屏顺序，这里再加两层保险：切换动画期间暂停上屏；全屏期间把图层标成不透明度未知，
// 让系统继续走合成（和窗口模式一样的路径），并跟随垂直同步。退出全屏后恢复原设置。
- (void)windowWillEnterFullScreen:(NSNotification *)note
{
    atomic_store(&fs_transition, 1);
    layer.opaque = NO;
    layer.displaySyncEnabled = YES;
}

- (void)windowDidEnterFullScreen:(NSNotification *)note
{
    atomic_store(&fs_transition, 0);
    [self requestRedraw];
}

- (void)windowDidFailToEnterFullScreen:(NSWindow *)w
{
    atomic_store(&fs_transition, 0);
    layer.opaque = YES;
    layer.displaySyncEnabled = display_sync ? YES : NO;
    [self requestRedraw];
}

- (void)windowWillExitFullScreen:(NSNotification *)note
{
    atomic_store(&fs_transition, 1);
}

- (void)windowDidExitFullScreen:(NSNotification *)note
{
    layer.opaque = YES;
    layer.displaySyncEnabled = display_sync ? YES : NO;
    atomic_store(&fs_transition, 0);
    [self requestRedraw];
}

- (void)windowDidFailToExitFullScreen:(NSWindow *)w
{
    atomic_store(&fs_transition, 0);
    [self requestRedraw];
}

- (void)windowDidResignKey:(NSNotification *)note
{
    // 窗口失去焦点后收不到按键抬起，先让主机把所有键都抬起来
    [self releaseAllInput];
    [window invalidateCursorRectsForView:view];
}

- (void)windowDidBecomeKey:(NSNotification *)note
{
    [window invalidateCursorRectsForView:view];
}

- (BOOL)windowShouldClose:(NSWindow *)sender
{
    [self pushEvent:PWP_EVENT_QUIT];
    return YES;
}

- (void)windowWillClose:(NSNotification *)note
{
    [self pushEvent:PWP_EVENT_QUIT];
}

- (void)pushMenuAction:(GgycMenuAction)act
{
    pthread_mutex_lock(&action_lock);
    uint32_t idx = (action_head + action_count) % 32;
    action_ring[idx] = act;
    if (action_count < 32) {
        action_count++;
    } else {
        action_head = (action_head + 1) % 32;
    }
    pthread_mutex_unlock(&action_lock);
}

- (void)onSelectProfileItem:(NSMenuItem *)sender
{
    int64_t packed = sender.tag;
    int32_t h = (int32_t)((packed >> 16) & 0xffff);
    int32_t fps = (int32_t)((packed >> 8) & 0xff);
    int32_t q = (int32_t)(packed & 0xff);
    [self pushMenuAction:(GgycMenuAction){GGYC_ACTION_SET_PROFILE, h, fps, q}];
}

- (void)onSelectMonitorItem:(NSMenuItem *)sender
{
    [self pushMenuAction:(GgycMenuAction){GGYC_ACTION_SET_MONITOR, (int32_t)sender.tag, 0, 0}];
}

- (void)showSettingsMenuAt:(NSPoint)loc
{
    pthread_mutex_lock(&lock);
    int curH = menu_height > 0 ? menu_height : 1080;
    int curFps = menu_fps > 0 ? menu_fps : 60;
    int curQ = menu_quality;
    int curMon = menu_monitor;
    int monCount = menu_monitor_count;
    GgycMonitorEntry mons[GGYC_MAX_MONITORS];
    if (monCount > 0) {
        memcpy(mons, menu_monitors, sizeof(GgycMonitorEntry) * monCount);
    }
    pthread_mutex_unlock(&lock);

    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"GGYC 设置"];
    NSMenuItem *resTitle = [[NSMenuItem alloc] initWithTitle:@"分辨率" action:nil keyEquivalent:@""];
    resTitle.enabled = NO;
    [menu addItem:resTitle];
    const int heights[4] = {720, 1080, 1440, 2160};
    NSString *hLabels[4] = {@"720p (1280×720)", @"1080p (1920×1080)", @"2K (2560×1440)", @"4K (3840×2160)"};
    for (int i = 0; i < 4; i++) {
        NSMenuItem *it = [[NSMenuItem alloc] initWithTitle:hLabels[i]
                                                    action:@selector(onSelectProfileItem:)
                                             keyEquivalent:@""];
        it.target = self;
        it.tag = ((int64_t)heights[i] << 16) | ((int64_t)curFps << 8) | (int64_t)curQ;
        it.state = (curH == heights[i]) ? NSControlStateValueOn : NSControlStateValueOff;
        [menu addItem:it];
    }

    [menu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *fpsTitle = [[NSMenuItem alloc] initWithTitle:@"帧率" action:nil keyEquivalent:@""];
    fpsTitle.enabled = NO;
    [menu addItem:fpsTitle];
    const int fpsList[3] = {30, 60, 90};
    for (int i = 0; i < 3; i++) {
        NSMenuItem *it = [[NSMenuItem alloc] initWithTitle:[NSString stringWithFormat:@"%d fps", fpsList[i]]
                                                    action:@selector(onSelectProfileItem:)
                                             keyEquivalent:@""];
        it.target = self;
        it.tag = ((int64_t)curH << 16) | ((int64_t)fpsList[i] << 8) | (int64_t)curQ;
        it.state = (curFps == fpsList[i]) ? NSControlStateValueOn : NSControlStateValueOff;
        [menu addItem:it];
    }

    [menu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *qTitle = [[NSMenuItem alloc] initWithTitle:@"画质" action:nil keyEquivalent:@""];
    qTitle.enabled = NO;
    [menu addItem:qTitle];
    NSString *qLabels[2] = {@"标准", @"高清 (1.5× 码率)"};
    for (int q = 0; q < 2; q++) {
        NSMenuItem *it = [[NSMenuItem alloc] initWithTitle:qLabels[q]
                                                    action:@selector(onSelectProfileItem:)
                                             keyEquivalent:@""];
        it.target = self;
        it.tag = ((int64_t)curH << 16) | ((int64_t)curFps << 8) | (int64_t)q;
        it.state = (curQ == q) ? NSControlStateValueOn : NSControlStateValueOff;
        [menu addItem:it];
    }

    [menu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *monTitle = [[NSMenuItem alloc] initWithTitle:@"主机显示器" action:nil keyEquivalent:@""];
    monTitle.enabled = NO;
    [menu addItem:monTitle];
    NSMenuItem *pri = [[NSMenuItem alloc] initWithTitle:@"跟随主显示器"
                                                 action:@selector(onSelectMonitorItem:)
                                          keyEquivalent:@""];
    pri.target = self;
    pri.tag = -1;
    pri.state = (curMon < 0) ? NSControlStateValueOn : NSControlStateValueOff;
    [menu addItem:pri];
    for (int i = 0; i < monCount; i++) {
        // %s 按系统 C 字符串编码解释，中文会乱码；用 %@ 传 NSString
        NSString *lbl = [NSString stringWithFormat:@"显示器 %d (%dx%d)%@",
                         mons[i].index + 1, mons[i].width, mons[i].height,
                         mons[i].is_primary ? @" [主]" : @""];
        NSMenuItem *it = [[NSMenuItem alloc] initWithTitle:lbl
                                                    action:@selector(onSelectMonitorItem:)
                                             keyEquivalent:@""];
        it.target = self;
        it.tag = mons[i].index;
        it.state = (curMon == mons[i].index) ? NSControlStateValueOn : NSControlStateValueOff;
        [menu addItem:it];
    }

    [menu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *fs = [[NSMenuItem alloc] initWithTitle:@"切换全屏" action:@selector(toggleFS) keyEquivalent:@""];
    fs.target = self;
    [menu addItem:fs];
    NSMenuItem *qt = [[NSMenuItem alloc] initWithTitle:@"断开连接" action:@selector(quitAction:) keyEquivalent:@""];
    qt.target = self;
    [menu addItem:qt];

    [menu popUpMenuPositioningItem:nil atLocation:loc inView:view];
}

- (void)quitAction:(id)sender
{
    [self pushEvent:PWP_EVENT_QUIT];
    [self pushMenuAction:(GgycMenuAction){GGYC_ACTION_QUIT, 0, 0, 0}];
}

- (void)settingsAction:(id)sender
{
    [self pushEvent:PWP_EVENT_SETTINGS];
    if (view) {
        [self showSettingsMenuAt:NSMakePoint(view.bounds.size.width * 0.5, view.bounds.size.height * 0.5)];
    }
}

- (BOOL)buildPipelines
{
    NSError *err = nil;
    id<MTLLibrary> lib = [device newLibraryWithSource:kShaderSource options:nil error:&err];
    if (!lib) {
        pwp_set_error([NSString stringWithFormat:@"shader compile failed: %@", err].UTF8String);
        return NO;
    }
    id<MTLFunction> vs = [lib newFunctionWithName:@"vs"];
    NSString *frags[3] = {@"fs_nv12", @"fs_i420", @"fs_overlay"};
    id<MTLRenderPipelineState> out[3] = {nil, nil, nil};
    for (int i = 0; i < 3; i++) {
        MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
        d.vertexFunction = vs;
        d.fragmentFunction = [lib newFunctionWithName:frags[i]];
        d.colorAttachments[0].pixelFormat = MTLPixelFormatBGRA8Unorm;
        if (i == 2) {
            d.colorAttachments[0].blendingEnabled = YES;
            d.colorAttachments[0].sourceRGBBlendFactor = MTLBlendFactorOne;
            d.colorAttachments[0].sourceAlphaBlendFactor = MTLBlendFactorOne;
            d.colorAttachments[0].destinationRGBBlendFactor = MTLBlendFactorOneMinusSourceAlpha;
            d.colorAttachments[0].destinationAlphaBlendFactor = MTLBlendFactorOneMinusSourceAlpha;
        }
        out[i] = [device newRenderPipelineStateWithDescriptor:d error:&err];
        if (!out[i]) {
            pwp_set_error([NSString stringWithFormat:@"pipeline %@ failed: %@", frags[i], err].UTF8String);
            return NO;
        }
    }
    psNV12 = out[0];
    psI420 = out[1];
    psOverlay = out[2];
    return YES;
}

- (void)buildMenu
{
    NSMenu *bar = [NSMenu new];
    NSMenuItem *appItem = [NSMenuItem new];
    [bar addItem:appItem];
    NSMenu *appMenu = [NSMenu new];
    // 不给菜单绑定裸 S 键：菜单快捷键会吞掉所有 s 按键（M2 转发键盘时会冲突）。
    // 视频窗口里按 S 打开设置由 PwpView keyDown 处理。
    // 这里的 ⌃⌥⇧ 快捷键只用于显示：实际由 PwpView 的 handleLocalChord 先处理。
    NSEventModifierFlags chord = NSEventModifierFlagControl | NSEventModifierFlagOption | NSEventModifierFlagShift;
    controlItem = [[NSMenuItem alloc] initWithTitle:@"控制远程电脑" action:@selector(toggleControlAction:)
                                      keyEquivalent:@"z"];
    controlItem.keyEquivalentModifierMask = chord;
    controlItem.target = self;
    [appMenu addItem:controlItem];
    NSMenuItem *settings = [[NSMenuItem alloc] initWithTitle:@"串流设置" action:@selector(settingsAction:)
                                               keyEquivalent:@"s"];
    settings.keyEquivalentModifierMask = chord;
    settings.target = self;
    [appMenu addItem:settings];
    NSMenuItem *quit = [[NSMenuItem alloc] initWithTitle:@"退出 GGYC" action:@selector(quitAction:)
                                           keyEquivalent:@"q"];
    quit.target = self;
    [appMenu addItem:quit];
    appItem.submenu = appMenu;
    NSMenuItem *viewItem = [NSMenuItem new];
    [bar addItem:viewItem];
    NSMenu *viewMenu = [[NSMenu alloc] initWithTitle:@"View"];
    NSMenuItem *fs = [[NSMenuItem alloc] initWithTitle:@"Enter Full Screen" action:@selector(toggleFullScreen:)
                                         keyEquivalent:@"f"];
    fs.keyEquivalentModifierMask = chord;
    [viewMenu addItem:fs];
    viewItem.submenu = viewMenu;
    [NSApp setMainMenu:bar];
}

// Main thread only.
- (void)createWindow:(const char *)title
{
    [NSApplication sharedApplication];
    [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
    [self buildMenu];
    NSRect rect = NSMakeRect(0, 0, 1280, 720);
    window = [[NSWindow alloc] initWithContentRect:rect
                                         styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                                                   NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskResizable
                                           backing:NSBackingStoreBuffered
                                             defer:NO];
    baseTitle = [NSString stringWithUTF8String:title ? title : "GGYC"];
    window.title = baseTitle;
    window.delegate = self;
    window.acceptsMouseMovedEvents = YES;
    NSImage *blank = [[NSImage alloc] initWithSize:NSMakeSize(16, 16)];
    [blank lockFocus];
    [[NSColor clearColor] set];
    NSRectFill(NSMakeRect(0, 0, 16, 16));
    [blank unlockFocus];
    blankCursor = [[NSCursor alloc] initWithImage:blank hotSpot:NSZeroPoint];
    window.releasedWhenClosed = NO;
    window.collectionBehavior |= NSWindowCollectionBehaviorFullScreenPrimary;
    window.minSize = NSMakeSize(320, 180);
    window.backgroundColor = NSColor.blackColor;
    view = [[PwpView alloc] initWithFrame:rect];
    view.presenter = self;
    view.wantsLayer = YES;
    layer = (CAMetalLayer *)view.layer;
    layer.device = device;
    layer.pixelFormat = MTLPixelFormatBGRA8Unorm;
    layer.framebufferOnly = YES;
    layer.opaque = YES;
    layer.displaySyncEnabled = display_sync ? YES : NO;
    layer.presentsWithTransaction = NO;
    layer.maximumDrawableCount = max_drawables;
    window.contentView = view;
    [window center];
    [window makeKeyAndOrderFront:nil];
    [window makeFirstResponder:view];
    [NSApp activateIgnoringOtherApps:YES];
    [view syncDrawableSize];
    [self refreshControlUI];
    // Esc 在到达视图之前就会被全屏窗口拿去退出全屏，所以在应用分发事件之前先截下来转发给主机。
    __weak PwpPresenter *weakSelf = self;
    keyMonitor = [NSEvent addLocalMonitorForEventsMatchingMask:NSEventMaskKeyDown
                                                       handler:^NSEvent *(NSEvent *event) {
        PwpPresenter *me = weakSelf;
        if (me && event.keyCode == 0x35 && event.window == me->window && [me controlling] &&
            !(event.modifierFlags & (NSEventModifierFlagCommand | NSEventModifierFlagControl))) {
            [me emitInput:GGYC_IN_KEY a:0x35 b:1];
            return nil;
        }
        return event;
    }];
    if (getenv("PWP_DEBUG")) {
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
            fprintf(stderr, "pwp: window visible=%d occlusion=%lu key=%d onActiveSpace=%d screen=%s frame=%s\n",
                    window.isVisible, (unsigned long)window.occlusionState, window.isKeyWindow,
                    window.onActiveSpace, window.screen.localizedName.UTF8String,
                    NSStringFromRect(window.frame).UTF8String);
        });
    }
}

- (void)fitWindowToVideo:(int)w height:(int)h
{
    // Main thread. First frame: pick a sensible size; every frame size change: update the aspect lock.
    window.contentAspectRatio = NSMakeSize(w, h);
    if (sized_once || (window.styleMask & NSWindowStyleMaskFullScreen)) {
        return;
    }
    sized_once = 1;
    NSRect vis = window.screen.visibleFrame;
    CGFloat maxw = MIN(1600.0, vis.size.width * 0.85), maxh = MIN(900.0, vis.size.height * 0.85 - 28);
    CGFloat scale = MIN(1.0, MIN(maxw / w, maxh / h));
    [window setContentSize:NSMakeSize(round(w * scale), round(h * scale))];
    [window center];
}


// ---- Rendering (render thread) ----------------------------------------------------------------------
- (void)encodeFrame:(PwpFrame *)f overlay:(id<MTLTexture>)ov ow:(int)ow oh:(int)oh target:(id<MTLTexture>)target
                size:(CGSize)ds cb:(id<MTLCommandBuffer>)cb
{
    @autoreleasepool {
        MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor renderPassDescriptor];
        pass.colorAttachments[0].texture = target;
        pass.colorAttachments[0].loadAction = MTLLoadActionClear;
        pass.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 1);
        pass.colorAttachments[0].storeAction = MTLStoreActionStore;
        id<MTLRenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:pass];

        // Aspect-fit rectangle in NDC (half extents).
        double scale = MIN(ds.width / f->width, ds.height / f->height);
        float hx = (float)(f->width * scale / ds.width), hy = (float)(f->height * scale / ds.height);
        PwpUniforms u = {{-hx, -hy, hx, hy}, {f->kr, f->kb}, f->full, 0};
        [enc setRenderPipelineState:f->kind == 0 ? psNV12 : psI420];
        [enc setVertexBytes:&u length:sizeof(u) atIndex:0];
        [enc setFragmentBytes:&u length:sizeof(u) atIndex:0];
        for (int i = 0; i < (f->kind == 0 ? 2 : 3); i++) {
            [enc setFragmentTexture:f->tex[i] atIndex:i];
        }
        [enc drawPrimitives:MTLPrimitiveTypeTriangleStrip vertexStart:0 vertexCount:4];

        if (ov) {
            double dw = round(ow * (double)f->height / 1080.0), dh = round(oh * (double)f->height / 1080.0);
            double px = f->width - dw - 18, py = f->height - dh - 18;
            PwpUniforms uo = {{(float)(-hx + 2 * hx * px / f->width), (float)(hy - 2 * hy * (py + dh) / f->height),
                               (float)(-hx + 2 * hx * (px + dw) / f->width), (float)(hy - 2 * hy * py / f->height)},
                              {0, 0}, 0, 0};
            [enc setRenderPipelineState:psOverlay];
            [enc setVertexBytes:&uo length:sizeof(uo) atIndex:0];
            [enc setFragmentTexture:ov atIndex:0];
            [enc drawPrimitives:MTLPrimitiveTypeTriangleStrip vertexStart:0 vertexCount:4];
        }
        [enc endEncoding];
    }
}

- (void)snapshotFrame:(PwpFrame *)f overlay:(id<MTLTexture>)ov ow:(int)ow oh:(int)oh size:(CGSize)ds path:(const char *)path
{
    // Test hook: draw the frame once more into an offscreen texture and dump it as a binary PPM.
    MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                                                 width:(NSUInteger)ds.width
                                                                                height:(NSUInteger)ds.height
                                                                             mipmapped:NO];
    d.usage = MTLTextureUsageRenderTarget;
    d.storageMode = MTLStorageModeShared;
    id<MTLTexture> tex = [device newTextureWithDescriptor:d];
    id<MTLCommandBuffer> cb = [queue commandBuffer];
    [self encodeFrame:f overlay:ov ow:ow oh:oh target:tex size:ds cb:cb];
    [cb commit];
    [cb waitUntilCompleted];
    size_t w = (size_t)ds.width, h = (size_t)ds.height;
    uint8_t *px = malloc(w * h * 4);
    [tex getBytes:px bytesPerRow:w * 4 fromRegion:MTLRegionMake2D(0, 0, w, h) mipmapLevel:0];
    FILE *fp = fopen(path, "wb");
    if (fp) {
        fprintf(fp, "P6\n%zu %zu\n255\n", w, h);
        for (size_t i = 0; i < w * h; i++) {
            uint8_t rgb[3] = {px[i * 4 + 2], px[i * 4 + 1], px[i * 4]};
            fwrite(rgb, 1, 3, fp);
        }
        fclose(fp);
    }
    free(px);
}

- (void)render:(PwpFrame *)f
{
    @autoreleasepool {
        CGSize ds = layer.drawableSize;
        if (ds.width < 1 || ds.height < 1 || atomic_load(&fs_transition)) {
            return;
        }
        id<MTLTexture> ov;
        int ow, oh;
        pthread_mutex_lock(&lock);
        ov = overlay;
        ow = overlay_w;
        oh = overlay_h;
        pthread_mutex_unlock(&lock);

        id<CAMetalDrawable> drawable = [layer nextDrawable];
        if (!drawable) {
            pthread_mutex_lock(&lock);
            c.no_drawable++;
            pthread_mutex_unlock(&lock);
            return;
        }
        id<MTLCommandBuffer> cb = [queue commandBuffer];
        [self encodeFrame:f overlay:ov ow:ow oh:oh target:drawable.texture size:ds cb:cb];
        char *snap = NULL;
        pthread_mutex_lock(&lock);
        snap = snap_path;
        snap_path = NULL;
        pthread_mutex_unlock(&lock);
        if (snap) {
            [self snapshotFrame:f overlay:ov ow:ow oh:oh size:ds path:snap];
            free(snap);
        }
        // 0 = presentDrawable (presentedTime stays 0), 1 = scheduled + present, 2 = present right after commit.
        // 默认用 1：必须等命令缓冲被调度后再 present。模式 2 会在 GPU 还没开始画这张 drawable 时就把它交给显示端；
        // 窗口模式下由合成器兜底，全屏直接送显时这张表面先被显示管线占住，我们的提交就卡死在内核显卡驱动里，
        // WindowServer 也跟着卡死（2026-12-06 两次整机登出，堆栈都停在 commit → AGX 内核等待）。
        static int present_mode = -1;
        if (present_mode < 0) {
            present_mode = getenv("PWP_PRESENT_MODE") ? atoi(getenv("PWP_PRESENT_MODE")) : 1;
        }
        if (present_mode == 0) { [cb presentDrawable:drawable]; }
        uint64_t pts = f->pts, done = f->decode_done_ns;
        int codec = f->codec, flags = f->uploaded ? 1 : 0;
        // Two completions feed one record: the drawable presented handler (presentedTime, 0 when
        // displaySyncEnabled = NO) and the command buffer completion (GPU end). The later one pushes it.
        PwpPend *pend = [PwpPend new];
        pend->st = (PwpStat){pts, done, 0, 0, 0, codec, flags};
        PwpPresenter *me = self;
        [drawable addPresentedHandler:^(id<MTLDrawable> dr) {
            double t = dr.presentedTime;
            pend->presented_ns = t > 0 ? (uint64_t)(t * 1e9) : 0;
            [me finishPend:pend];
        }];
        [cb addCompletedHandler:^(id<MTLCommandBuffer> b) {
            (void)f;  // keep textures alive until the GPU is done
            double ge = b.GPUEndTime;
            pend->st.gpu_end_ns = ge > 0 ? (uint64_t)(ge * 1e9) : pwp_now_ns();
            [me finishPend:pend];
        }];
        pend->st.submit_ns = pwp_now_ns();
        [cb commit];
        if (present_mode == 1) { [cb waitUntilScheduled]; [drawable present]; }
        if (present_mode == 2) { [drawable present]; }
    }
}

- (void)renderLoop
{
    set_qos_interactive();
    pthread_setname_np("pwp-render");
    for (;;) {
        PwpFrame *f = nil;
        pthread_mutex_lock(&lock);
        while (!stop && !pending && !redraw) {
            pthread_cond_wait(&cond, &lock);
        }
        if (stop) {
            pthread_mutex_unlock(&lock);
            return;
        }
        if (pending) {
            f = pending;
            pending = nil;
            last = f;
        } else {
            f = last;
            c.redraws++;
        }
        redraw = 0;
        int changed = f && (c.video_w != f->width || c.video_h != f->height);
        if (f) {
            c.video_w = f->width;
            c.video_h = f->height;
        }
        pthread_mutex_unlock(&lock);
        if (!f) {
            continue;
        }
        if (changed) {
            int w = f->width, h = f->height;
            dispatch_async(dispatch_get_main_queue(), ^{ [self fitWindowToVideo:w height:h]; });
        }
        [self render:f];
    }
}

- (void)submit:(PwpFrame *)f
{
    pthread_mutex_lock(&lock);
    if (pending) {
        c.replaced++;
    }
    pending = f;
    c.submitted++;
    if (f->uploaded) {
        c.uploaded++;
    } else {
        c.zero_copy++;
    }
    pthread_cond_signal(&cond);
    pthread_mutex_unlock(&lock);
}
@end

// ---- Frame construction -----------------------------------------------------------------------------
// 把 NV12 CVPixelBuffer 的两个平面包装成 Metal 纹理（零拷贝）。H.264 拉取线程与 HEVC 解码回调线程
// 可能并发调用（切换编码的瞬间），CVMetalTextureCache 不保证线程安全，这里统一串行化。
// 成功返回 1，*t0 / *t1 由调用方持有；失败返回 0 且不留下任何引用。
static int pwp_cache_wrap_nv12(PwpPresenter *p, CVPixelBufferRef pb, CVMetalTextureRef *t0, CVMetalTextureRef *t1)
{
    *t0 = NULL;
    *t1 = NULL;
    pthread_mutex_lock(&p->cache_lock);
    CVReturn r0 = CVMetalTextureCacheCreateTextureFromImage(
        NULL, p->cache, pb, NULL, MTLPixelFormatR8Unorm, CVPixelBufferGetWidthOfPlane(pb, 0),
        CVPixelBufferGetHeightOfPlane(pb, 0), 0, t0);
    CVReturn r1 = CVMetalTextureCacheCreateTextureFromImage(
        NULL, p->cache, pb, NULL, MTLPixelFormatRG8Unorm, CVPixelBufferGetWidthOfPlane(pb, 1),
        CVPixelBufferGetHeightOfPlane(pb, 1), 1, t1);
    int ok = r0 == kCVReturnSuccess && r1 == kCVReturnSuccess && *t0 && *t1;
    if (ok && (++p->cache_flush_n & 255) == 0) {
        CVMetalTextureCacheFlush(p->cache, 0);
    }
    pthread_mutex_unlock(&p->cache_lock);
    if (!ok) {
        if (*t0) CFRelease(*t0);
        if (*t1) CFRelease(*t1);
        *t0 = NULL;
        *t1 = NULL;
    }
    return ok;
}

static void parse_colorimetry(const char *s, float *kr, float *kb, int *full)
{
    *kr = 0.2126f;
    *kb = 0.0722f;
    if (!s) {
        return;
    }
    if (strstr(s, "bt601") || strstr(s, "smpte170m") || strstr(s, "bt470")) {
        *kr = 0.299f;
        *kb = 0.114f;
    } else if (strstr(s, "bt2020")) {
        *kr = 0.2627f;
        *kb = 0.0593f;
    } else if (strchr(s, ':')) {
        int range = 0, matrix = 0;
        if (sscanf(s, "%d:%d", &range, &matrix) == 2) {
            *full = range == 1;
            if (matrix == 4) {
                *kr = 0.299f;
                *kb = 0.114f;
            } else if (matrix == 6) {
                *kr = 0.2627f;
                *kb = 0.0593f;
            }
        }
    }
}

static id<MTLTexture> make_tex(id<MTLDevice> dev, MTLPixelFormat fmt, int w, int h)
{
    MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:fmt width:w height:h mipmapped:NO];
    d.usage = MTLTextureUsageShaderRead;
    d.storageMode = MTLStorageModeShared;
    return [dev newTextureWithDescriptor:d];
}

// Takes ownership of `sample` on success (stored in the frame); returns nil otherwise (caller unrefs).
static PwpFrame *frame_from_sample(PwpPresenter *p, void *sample, int codec, uint64_t done_ns)
{
    void *buf = G.gst_sample_get_buffer(sample);
    void *caps = G.gst_sample_get_caps(sample);
    if (!buf || !caps) {
        return nil;
    }
    void *st = G.gst_caps_get_structure(caps, 0);
    int w = 0, h = 0;
    G.gst_structure_get_int(st, "width", &w);
    G.gst_structure_get_int(st, "height", &h);
    const char *fmt = G.gst_structure_get_string(st, "format");
    if (w <= 0 || h <= 0 || !fmt) {
        return nil;
    }
    int kind = !strcmp(fmt, "NV12") ? 0 : (!strcmp(fmt, "I420") ? 1 : -1);
    if (kind < 0) {
        pwp_set_error("unsupported pixel format");
        return nil;
    }
    if (getenv("PWP_DEBUG") && G.gst_buffer_iterate_meta && G.g_type_name) {
        static int once;
        if (!once++) {
            gpointer state = NULL, m;
            while ((m = G.gst_buffer_iterate_meta(buf, &state))) {
                void *info = *(void **)((char *)m + 8);
                fprintf(stderr, "pwp: buffer meta api=%s\n", G.g_type_name(*(size_t *)info));
            }
            fprintf(stderr, "pwp: caps format=%s %dx%d coreVideoMetaApiType=%zu\n", fmt, w, h, G.core_video_meta_api);
        }
    }
    PwpFrame *f = [PwpFrame new];
    f->kind = kind;
    f->width = w;
    f->height = h;
    f->codec = codec;
    f->pts = ((PwpBuffer *)buf)->pts;
    f->decode_done_ns = done_ns;
    int full = 0;
    parse_colorimetry(G.gst_structure_get_string(st, "colorimetry"), &f->kr, &f->kb, &full);

    if (!G.core_video_meta_api) {
        G.core_video_meta_api = G.g_type_from_name("GstCoreVideoMetaAPI");  // registered on first use
    }
    if (kind == 0 && !p->force_upload && G.core_video_meta_api) {
        char *meta = G.gst_buffer_get_meta(buf, G.core_video_meta_api);
        CVPixelBufferRef pb = NULL;
        if (meta) {
            for (int off = 24; off >= 16 && !pb; off -= 8) {
                CFTypeRef cand = *(CFTypeRef *)(meta + off);
                if (cand && CFGetTypeID(cand) == CVPixelBufferGetTypeID()) {
                    pb = (CVPixelBufferRef)cand;
                }
            }
        }
        pthread_mutex_lock(&p->lock);
        p->c.cv_meta_found = pb ? 1 : -1;
        pthread_mutex_unlock(&p->lock);
        if (pb && CVPixelBufferGetIOSurface(pb) && CVPixelBufferGetPlaneCount(pb) == 2) {
            OSType pf = CVPixelBufferGetPixelFormatType(pb);
            f->full = (pf == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange) ? 1 : (float)full;
            CVMetalTextureRef t0 = NULL, t1 = NULL;
            if (pwp_cache_wrap_nv12(p, pb, &t0, &t1)) {
                f->cvtex[0] = t0;
                f->cvtex[1] = t1;
                f->tex[0] = CVMetalTextureGetTexture(t0);
                f->tex[1] = CVMetalTextureGetTexture(t1);
                f->gstobj = sample;
                return f;
            }
        }
    }

    // Fallback: upload the mapped planes (one CPU copy into shared Metal textures).
    PwpMapInfo mi;
    if (!G.gst_buffer_map(buf, &mi, 1 /*READ*/)) {
        return nil;
    }
    size_t off[3] = {0, 0, 0};
    int stride[3] = {w, w, w};
    if (kind == 1) {
        stride[1] = stride[2] = w / 2;
        off[1] = (size_t)w * h;
        off[2] = off[1] + (size_t)(w / 2) * (h / 2);
    } else {
        off[1] = (size_t)w * h;
    }
    PwpVideoMeta *vm = G.gst_buffer_get_video_meta ? G.gst_buffer_get_video_meta(buf) : NULL;
    if (vm && vm->n_planes >= (kind == 0 ? 2u : 3u)) {
        for (int i = 0; i < (kind == 0 ? 2 : 3); i++) {
            off[i] = vm->offset[i];
            stride[i] = vm->stride[i];
        }
    }
    f->full = (float)full;
    f->tex[0] = make_tex(p->device, MTLPixelFormatR8Unorm, w, h);
    [f->tex[0] replaceRegion:MTLRegionMake2D(0, 0, w, h) mipmapLevel:0 withBytes:mi.data + off[0] bytesPerRow:stride[0]];
    if (kind == 0) {
        f->tex[1] = make_tex(p->device, MTLPixelFormatRG8Unorm, w / 2, h / 2);
        [f->tex[1] replaceRegion:MTLRegionMake2D(0, 0, w / 2, h / 2) mipmapLevel:0 withBytes:mi.data + off[1]
                     bytesPerRow:stride[1]];
    } else {
        for (int i = 1; i < 3; i++) {
            f->tex[i] = make_tex(p->device, MTLPixelFormatR8Unorm, w / 2, h / 2);
            [f->tex[i] replaceRegion:MTLRegionMake2D(0, 0, w / 2, h / 2) mipmapLevel:0 withBytes:mi.data + off[i]
                         bytesPerRow:stride[i]];
        }
    }
    G.gst_buffer_unmap(buf, &mi);
    f->uploaded = 1;
    f->gstobj = sample;
    return f;
}

static void *pull_thread_main(void *arg)
{
    PwpSource *src = arg;
    PwpPresenter *p = (__bridge PwpPresenter *)src->owner;
    set_qos_interactive();
    while (!atomic_load(&p->src_stop)) {
        @autoreleasepool {
            void *sample = G.gst_app_sink_try_pull_sample(src->sink, 50ULL * 1000000ULL);
            if (!sample) {
                continue;
            }
            uint64_t done = pwp_now_ns();
            if (atomic_load(&p->active) != src->codec) {
                pthread_mutex_lock(&p->lock);
                p->c.inactive_dropped++;
                pthread_mutex_unlock(&p->lock);
                G.gst_mini_object_unref(sample);
                continue;
            }
            void *dbuf = G.gst_sample_get_buffer(sample);
            if (dbuf) {
                pthread_mutex_lock(&p->ring_lock);
                uint32_t di = (p->dec_head + p->dec_count) % PWP_DEC_RING;
                p->dec_pts[di] = ((PwpBuffer *)dbuf)->pts;
                p->dec_done[di] = done;
                if (p->dec_count < PWP_DEC_RING) {
                    p->dec_count++;
                } else {
                    p->dec_head = (p->dec_head + 1) % PWP_DEC_RING;
                }
                pthread_mutex_unlock(&p->ring_lock);
            }
            PwpFrame *f = frame_from_sample(p, sample, src->codec, done);
            if (!f) {
                pthread_mutex_lock(&p->lock);
                p->c.errors++;
                pthread_mutex_unlock(&p->lock);
                G.gst_mini_object_unref(sample);
                continue;
            }
            [p submit:f];
        }
    }
    return NULL;
}

// ---- HEVC: VideoToolbox used directly ---------------------------------------------------------------
// GStreamer's vtdec holds HEVC output in a reorder queue whose length depends only on the resolution
// (16 frames at 1080p, about 270 ms at 60 fps) and offers no way to turn it off. Our stream has no
// B-frames, so we feed VideoToolbox ourselves and present every frame as soon as it is decoded.
static void dec_ring_push(PwpPresenter *p, uint64_t pts, uint64_t done)
{
    pthread_mutex_lock(&p->ring_lock);
    uint32_t di = (p->dec_head + p->dec_count) % PWP_DEC_RING;
    p->dec_pts[di] = pts;
    p->dec_done[di] = done;
    if (p->dec_count < PWP_DEC_RING) {
        p->dec_count++;
    } else {
        p->dec_head = (p->dec_head + 1) % PWP_DEC_RING;
    }
    pthread_mutex_unlock(&p->ring_lock);
}

typedef struct {
    pthread_mutex_t lock;
    VTDecompressionSessionRef session;
    CMVideoFormatDescriptionRef fmt;
    NSData *ps[3];  // VPS, SPS, PPS the current format description was built from
    atomic_int failed;  // a decode error happened: wait for the next keyframe
} PwpHevc;
static PwpHevc g_hevc = {.lock = PTHREAD_MUTEX_INITIALIZER};

static void hevc_teardown_locked(void)
{
    if (g_hevc.session) {
        VTDecompressionSessionWaitForAsynchronousFrames(g_hevc.session);
        VTDecompressionSessionInvalidate(g_hevc.session);
        CFRelease(g_hevc.session);
        g_hevc.session = NULL;
    }
    if (g_hevc.fmt) {
        CFRelease(g_hevc.fmt);
        g_hevc.fmt = NULL;
    }
    for (int i = 0; i < 3; i++) {
        g_hevc.ps[i] = nil;
    }
}

static void hevc_output(void *refcon, void *frame_refcon, OSStatus status, VTDecodeInfoFlags info,
                        CVImageBufferRef image, CMTime pts_time, CMTime duration)
{
    (void)refcon; (void)info; (void)pts_time; (void)duration;
    uint64_t done = pwp_now_ns();
    uint64_t pts = (uint64_t)(uintptr_t)frame_refcon;
    PwpPresenter *p = g_presenter;
    if (!p) {
        return;
    }
    if (status != noErr || !image) {
        atomic_store(&g_hevc.failed, 1);
        pthread_mutex_lock(&p->lock);
        p->c.errors++;
        pthread_mutex_unlock(&p->lock);
        return;
    }
    if (atomic_load(&p->active) != PWP_CODEC_HEVC) {
        pthread_mutex_lock(&p->lock);
        p->c.inactive_dropped++;
        pthread_mutex_unlock(&p->lock);
        return;
    }
    @autoreleasepool {
        CVPixelBufferRef pb = (CVPixelBufferRef)image;
        if (!CVPixelBufferGetIOSurface(pb) || CVPixelBufferGetPlaneCount(pb) != 2) {
            atomic_store(&g_hevc.failed, 1);
            return;
        }
        dec_ring_push(p, pts, done);
        CVMetalTextureRef t0 = NULL, t1 = NULL;
        if (!pwp_cache_wrap_nv12(p, pb, &t0, &t1)) {
            pthread_mutex_lock(&p->lock);
            p->c.errors++;
            pthread_mutex_unlock(&p->lock);
            return;
        }
        PwpFrame *f = [PwpFrame new];
        f->kind = 0;
        f->width = (int)CVPixelBufferGetWidth(pb);
        f->height = (int)CVPixelBufferGetHeight(pb);
        f->codec = PWP_CODEC_HEVC;
        f->pts = pts;
        f->decode_done_ns = done;
        // BT.709 unless the stream says BT.601
        f->kr = 0.2126f;
        f->kb = 0.0722f;
        CFTypeRef matrix = CVBufferGetAttachment(pb, kCVImageBufferYCbCrMatrixKey, NULL);
        if (matrix && CFEqual(matrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4)) {
            f->kr = 0.299f;
            f->kb = 0.114f;
        }
        f->full = CVPixelBufferGetPixelFormatType(pb) == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange ? 1.0f : 0.0f;
        f->cvtex[0] = t0;
        f->cvtex[1] = t1;
        f->tex[0] = CVMetalTextureGetTexture(t0);
        f->tex[1] = CVMetalTextureGetTexture(t1);
        f->pixbuf = CVPixelBufferRetain(pb);
        [p submit:f];
    }
}

// (Re)creates the session when the parameter sets changed. Returns 0 on success.
static int hevc_configure_locked(NSData *vps, NSData *sps, NSData *pps)
{
    if (g_hevc.session && [g_hevc.ps[0] isEqualToData:vps] && [g_hevc.ps[1] isEqualToData:sps] &&
        [g_hevc.ps[2] isEqualToData:pps]) {
        return 0;
    }
    const uint8_t *ptrs[3] = {vps.bytes, sps.bytes, pps.bytes};
    const size_t sizes[3] = {vps.length, sps.length, pps.length};
    CMVideoFormatDescriptionRef fmt = NULL;
    OSStatus st = CMVideoFormatDescriptionCreateFromHEVCParameterSets(NULL, 3, ptrs, sizes, 4, NULL, &fmt);
    if (st != noErr || !fmt) {
        pwp_set_error("HEVC parameter sets rejected");
        return -1;
    }
    if (g_hevc.session && VTDecompressionSessionCanAcceptFormatDescription(g_hevc.session, fmt)) {
        if (g_hevc.fmt) {
            CFRelease(g_hevc.fmt);
        }
        g_hevc.fmt = fmt;
    } else {
        hevc_teardown_locked();
        NSDictionary *spec = @{(id)kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder : @YES};
        NSDictionary *attrs = @{
            (id)kCVPixelBufferPixelFormatTypeKey : @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
            (id)kCVPixelBufferMetalCompatibilityKey : @YES,
            (id)kCVPixelBufferIOSurfacePropertiesKey : @{},
        };
        VTDecompressionOutputCallbackRecord cb = {hevc_output, NULL};
        VTDecompressionSessionRef session = NULL;
        st = VTDecompressionSessionCreate(NULL, fmt, (__bridge CFDictionaryRef)spec,
                                          (__bridge CFDictionaryRef)attrs, &cb, &session);
        if (st != noErr || !session) {
            CFRelease(fmt);
            pwp_set_error("VideoToolbox HEVC session creation failed");
            return -1;
        }
        VTSessionSetProperty(session, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
        g_hevc.session = session;
        g_hevc.fmt = fmt;
    }
    g_hevc.ps[0] = vps;
    g_hevc.ps[1] = sps;
    g_hevc.ps[2] = pps;
    return 0;
}

PWP_EXPORT int pwp_hevc_supported(void)
{
    return VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) ? 1 : 0;
}

// Decodes one Annex-B access unit. Returns 0 = submitted, 1 = cannot decode until the next keyframe,
// -1 = error (see pwp_last_error).
PWP_EXPORT int pwp_hevc_decode(void *handle, const uint8_t *data, size_t len, uint64_t pts, int is_keyframe)
{
    if (!handle || !data || len < 5) {
        return -1;
    }
    if (atomic_load(&g_hevc.failed)) {
        if (!is_keyframe) {
            return 1;
        }
        atomic_store(&g_hevc.failed, 0);
    }
    NSData *ps[3] = {nil, nil, nil};
    uint8_t *out = malloc(len + 16);  // 3-byte start codes grow by one byte each; 16 is far more than an AU has
    if (!out) {
        return -1;
    }
    size_t out_len = 0, i = 0, nal_start = 0, n_vcl = 0, extra = 0;
    int have_nal = 0;
    // Walk the start codes; each NAL ends where the next start code begins.
    while (i <= len) {
        int sc = 0;
        if (i + 3 <= len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1) {
            sc = 3;
        } else if (i + 4 <= len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1) {
            sc = 4;
        }
        if (sc || i == len) {
            if (have_nal && i > nal_start) {
                const uint8_t *nal = data + nal_start;
                size_t n = i - nal_start;
                int type = (nal[0] >> 1) & 0x3f;
                if (type >= 32 && type <= 34) {
                    ps[type - 32] = [NSData dataWithBytes:nal length:n];
                } else if (type < 32) {
                    if (out_len + 4 + n > len + 16 + extra) {
                        extra = out_len + 4 + n;
                        uint8_t *grown = realloc(out, len + 16 + extra);
                        if (!grown) {
                            free(out);
                            return -1;
                        }
                        out = grown;
                    }
                    out[out_len] = (uint8_t)(n >> 24);
                    out[out_len + 1] = (uint8_t)(n >> 16);
                    out[out_len + 2] = (uint8_t)(n >> 8);
                    out[out_len + 3] = (uint8_t)n;
                    memcpy(out + out_len + 4, nal, n);
                    out_len += 4 + n;
                    n_vcl++;
                }
                // access unit delimiters and SEI are not needed for decoding
            }
            if (i == len) {
                break;
            }
            i += sc;
            nal_start = i;
            have_nal = 1;
        } else {
            i++;
        }
    }
    if (!n_vcl) {
        free(out);
        return 0;
    }

    pthread_mutex_lock(&g_hevc.lock);
    if (ps[0] && ps[1] && ps[2] && hevc_configure_locked(ps[0], ps[1], ps[2]) != 0) {
        pthread_mutex_unlock(&g_hevc.lock);
        free(out);
        return -1;
    }
    if (!g_hevc.session) {
        pthread_mutex_unlock(&g_hevc.lock);
        free(out);
        return 1;
    }
    CMBlockBufferRef bb = NULL;
    OSStatus st = CMBlockBufferCreateWithMemoryBlock(NULL, out, out_len, kCFAllocatorMalloc, NULL, 0, out_len, 0, &bb);
    if (st != noErr || !bb) {
        pthread_mutex_unlock(&g_hevc.lock);
        free(out);
        return -1;
    }
    CMSampleTimingInfo timing = {kCMTimeInvalid, CMTimeMake((int64_t)pts, 1000000000), kCMTimeInvalid};
    CMSampleBufferRef sb = NULL;
    st = CMSampleBufferCreateReady(NULL, bb, g_hevc.fmt, 1, 1, &timing, 1, &out_len, &sb);
    CFRelease(bb);  // the block buffer owns `out` now
    if (st != noErr || !sb) {
        pthread_mutex_unlock(&g_hevc.lock);
        return -1;
    }
    st = VTDecompressionSessionDecodeFrame(g_hevc.session, sb, kVTDecodeFrame_EnableAsynchronousDecompression,
                                           (void *)(uintptr_t)pts, NULL);
    CFRelease(sb);
    int rc = 0;
    if (st != noErr) {
        // typically kVTInvalidSessionErr after sleep or a GPU switch: start over at the next keyframe
        hevc_teardown_locked();
        atomic_store(&g_hevc.failed, 1);
        rc = 1;
    }
    pthread_mutex_unlock(&g_hevc.lock);
    return rc;
}

static void hevc_shutdown(void)
{
    pthread_mutex_lock(&g_hevc.lock);
    hevc_teardown_locked();
    atomic_store(&g_hevc.failed, 0);
    pthread_mutex_unlock(&g_hevc.lock);
}

// ---- C API ------------------------------------------------------------------------------------------
PWP_EXPORT const char *pwp_last_error(void)
{
    return g_error;
}

static void *render_thread_main(void *arg)
{
    PwpPresenter *p = (__bridge PwpPresenter *)arg;
    @autoreleasepool {
        [p renderLoop];
    }
    return NULL;
}

PWP_EXPORT void *pwp_create(int display_sync, int drawables, const char *title)
{
    pthread_once(&g_resolve_once, pwp_resolve_once);
    if (!G.ok) {
        char m[160];
        snprintf(m, sizeof(m), "GStreamer symbol missing: %s", G.missing);
        pwp_set_error(m);
        return NULL;
    }
    if (g_presenter) {
        pwp_set_error("presenter already exists");
        return NULL;
    }
    PwpPresenter *p = [PwpPresenter new];
    p->device = MTLCreateSystemDefaultDevice();
    if (!p->device) {
        pwp_set_error("no Metal device");
        return NULL;
    }
    p->queue = [p->device newCommandQueue];
    if (!p->queue || ![p buildPipelines]) {
        return NULL;
    }
    if (CVMetalTextureCacheCreate(NULL, NULL, p->device, NULL, &p->cache) != kCVReturnSuccess) {
        pwp_set_error("CVMetalTextureCacheCreate failed");
        return NULL;
    }
    pthread_mutex_init(&p->lock, NULL);
    pthread_cond_init(&p->cond, NULL);
    pthread_mutex_init(&p->ring_lock, NULL);
    pthread_mutex_init(&p->action_lock, NULL);
    pthread_mutex_init(&p->cache_lock, NULL);
    p->menu_height = 1080;
    p->menu_fps = 60;
    p->menu_quality = 0;
    p->menu_monitor = -1;
    p->display_sync = display_sync;
    p->max_drawables = drawables < 2 ? 2 : (drawables > 3 ? 3 : drawables);
    p->force_upload = getenv("PWP_FORCE_UPLOAD") != NULL;
    atomic_store(&p->active, PWP_CODEC_H264);
    NSString *t = title ? [NSString stringWithUTF8String:title] : @"GGYC";
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    dispatch_async(dispatch_get_main_queue(), ^{
        [p createWindow:t.UTF8String];
        dispatch_semaphore_signal(sem);
    });
    if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC)) != 0) {
        pwp_set_error("main thread did not run the window creation (is the NSApplication loop running?)");
        return NULL;
    }
    if (pthread_create(&p->render_thread, NULL, render_thread_main, (__bridge void *)p) != 0) {
        pwp_set_error("render thread creation failed");
        NSWindow *w = p->window;
        dispatch_async(dispatch_get_main_queue(), ^{
            [w close];
        });
        return NULL;
    }
    p->render_started = 1;
    g_presenter = p;
    return (void *)CFBridgingRetain(p);
}

PWP_EXPORT int pwp_attach_sink(void *handle, void *appsink, int codec)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p || p->n_sources >= 2) {
        return -1;
    }
    PwpSource *s = &p->sources[p->n_sources];
    s->sink = G.gst_object_ref(appsink);
    s->codec = codec;
    s->owner = handle;
    if (pthread_create(&s->thread, NULL, pull_thread_main, s) != 0) {
        G.gst_object_unref(s->sink);
        return -1;
    }
    s->running = 1;
    p->n_sources++;
    return 0;
}

PWP_EXPORT void pwp_stop_sources(void *handle)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return;
    }
    atomic_store(&p->src_stop, 1);
    hevc_shutdown();  // waits for decodes in flight, so no output callback runs after this
    for (int i = 0; i < p->n_sources; i++) {
        if (p->sources[i].running) {
            pthread_join(p->sources[i].thread, NULL);
            p->sources[i].running = 0;
            G.gst_object_unref(p->sources[i].sink);
        }
    }
    p->n_sources = 0;
}

PWP_EXPORT void pwp_destroy(void *handle)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return;
    }
    pwp_stop_sources(handle);
    pthread_mutex_lock(&p->lock);
    p->stop = 1;
    pthread_cond_signal(&p->cond);
    pthread_mutex_unlock(&p->lock);
    if (p->render_started) {
        pthread_join(p->render_thread, NULL);
    }
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    dispatch_async(dispatch_get_main_queue(), ^{
        if (p->keyMonitor) {
            [NSEvent removeMonitor:p->keyMonitor];
            p->keyMonitor = nil;
        }
        p->window.delegate = nil;
        [p->window orderOut:nil];
        [p->window close];
        dispatch_semaphore_signal(sem);
    });
    dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC));
    pthread_mutex_lock(&p->lock);
    p->pending = nil;
    p->last = nil;
    pthread_mutex_unlock(&p->lock);
    if (g_presenter == p) {
        g_presenter = nil;
    }
    if (p->cache) {
        CFRelease(p->cache);
        p->cache = NULL;
    }
    CFBridgingRelease(handle);
}

PWP_EXPORT void pwp_set_active(void *handle, int codec)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (p) {
        atomic_store(&p->active, codec);
    }
}

PWP_EXPORT int pwp_pw_attached(void)
{
    PwpPresenter *p = g_presenter;
    return p != nil && !p->stop;
}

// PyroWave RX engine hand-off. tex0..2 are the decoder's R8 plane textures (borrowed, retained here);
// `gstbuf` is the GstBuffer keeping their memory alive (ownership transfers). Always consumes gstbuf.
PWP_EXPORT void pwp_submit_pw(void *tex0, void *tex1, void *tex2, void *gstbuf, int w, int h, uint64_t pts,
                              uint64_t decode_done_ns)
{
    PwpPresenter *p = g_presenter;
    if (!p || atomic_load(&p->active) != PWP_CODEC_PYROWAVE) {
        if (p) {
            pthread_mutex_lock(&p->lock);
            p->c.inactive_dropped++;
            pthread_mutex_unlock(&p->lock);
        }
        G.gst_mini_object_unref(gstbuf);
        return;
    }
    PwpFrame *f = [PwpFrame new];
    f->kind = 1;
    f->width = w;
    f->height = h;
    f->tex[0] = (__bridge id<MTLTexture>)tex0;
    f->tex[1] = (__bridge id<MTLTexture>)tex1;
    f->tex[2] = (__bridge id<MTLTexture>)tex2;
    f->gstobj = gstbuf;
    f->kr = 0.2126f;
    f->kb = 0.0722f;
    f->full = getenv("PWP_PW_FULL_RANGE") ? 1.0f : 0.0f;
    f->pts = pts;
    f->decode_done_ns = decode_done_ns;
    f->codec = PWP_CODEC_PYROWAVE;
    [p submit:f];
}

PWP_EXPORT void pwp_set_overlay(void *handle, const void *bgra, int w, int h, int stride)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p || !bgra || w <= 0 || h <= 0) {
        return;
    }
    // 每次更新都写入一张新纹理再整体替换指针，不覆写旧纹理：旧纹理可能正被已提交、尚未完成的
    // command buffer 采样（命令缓冲默认 retain 其引用的资源，旧纹理会在 GPU 用完后自然释放）。
    // HUD 更新频率很低（远低于帧率），每次分配一张约 300 KB 的小纹理开销可忽略。
    id<MTLTexture> tex = make_tex(p->device, MTLPixelFormatBGRA8Unorm, w, h);
    if (!tex) {
        return;
    }
    [tex replaceRegion:MTLRegionMake2D(0, 0, w, h) mipmapLevel:0 withBytes:bgra bytesPerRow:stride];
    pthread_mutex_lock(&p->lock);
    p->overlay = tex;
    p->overlay_w = w;
    p->overlay_h = h;
    // 自上次 HUD 更新以来没有新帧上屏（画面静止或卡住）时主动重绘，HUD 和 RTT 曲线才会继续刷新
    int stale = p->c.presented == p->overlay_seen_presented;
    p->overlay_seen_presented = p->c.presented;
    pthread_mutex_unlock(&p->lock);
    if (stale) {
        [p requestRedraw];
    }
}

PWP_EXPORT int pwp_poll_event(void *handle)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    return p ? [p popEvent] : 0;
}

PWP_EXPORT int pwp_drain_stats(void *handle, void *out, int max)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return 0;
    }
    PwpStat *dst = out;
    pthread_mutex_lock(&p->ring_lock);
    int n = 0;
    while (n < max && p->ring_count > 0) {
        dst[n++] = p->ring[p->ring_head];
        p->ring_head = (p->ring_head + 1) % PWP_STAT_RING;
        p->ring_count--;
    }
    pthread_mutex_unlock(&p->ring_lock);
    return n;
}

// 取出解码完成记录：pts 与完成时刻（pwp_now 时钟，纳秒）
PWP_EXPORT int pwp_drain_decoded(void *handle, uint64_t *pts_out, uint64_t *done_out, int max)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p || !pts_out || !done_out) {
        return 0;
    }
    pthread_mutex_lock(&p->ring_lock);
    int n = 0;
    while (n < max && p->dec_count > 0) {
        pts_out[n] = p->dec_pts[p->dec_head];
        done_out[n] = p->dec_done[p->dec_head];
        n++;
        p->dec_head = (p->dec_head + 1) % PWP_DEC_RING;
        p->dec_count--;
    }
    pthread_mutex_unlock(&p->ring_lock);
    return n;
}

PWP_EXPORT void pwp_get_counters(void *handle, void *out)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return;
    }
    pthread_mutex_lock(&p->lock);
    memcpy(out, &p->c, sizeof(PwpCounters));
    pthread_mutex_unlock(&p->lock);
}

PWP_EXPORT int pwp_counters_size(void) { return (int)sizeof(PwpCounters); }
PWP_EXPORT int pwp_stat_size(void) { return (int)sizeof(PwpStat); }
PWP_EXPORT uint64_t pwp_now(void) { return pwp_now_ns(); }

// Test hook: synthesize a real NSEvent and route it through the window (1 = key S, 2 = right click,
// 3 = middle click, 4 = performClose, 5 = toggle full screen).
PWP_EXPORT void pwp_test_event(void *handle, int kind)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return;
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        NSWindow *w = p->window;
        NSInteger num = w.windowNumber;
        NSEvent *ev = nil;
        if (kind == 1) {
            ev = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint modifierFlags:0 timestamp:0
                              windowNumber:num context:nil characters:@"s" charactersIgnoringModifiers:@"s"
                                 isARepeat:NO keyCode:1];
        } else if (kind == 2 || kind == 3) {
            ev = [NSEvent mouseEventWithType:kind == 2 ? NSEventTypeRightMouseDown : NSEventTypeOtherMouseDown
                                    location:NSMakePoint(50, 50) modifierFlags:0 timestamp:0 windowNumber:num
                                     context:nil eventNumber:1 clickCount:1 pressure:1];
        }
        if (ev) {
            [w sendEvent:ev];
        } else if (kind == 4) {
            [w performClose:nil];
        } else if (kind == 5) {
            [p toggleFS];
        }
    });
}

// Test hook: the next rendered frame is also dumped (window-sized, binary PPM) to `path`.
PWP_EXPORT void pwp_snapshot(void *handle, const char *path)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p || !path) {
        return;
    }
    pthread_mutex_lock(&p->lock);
    free(p->snap_path);
    p->snap_path = strdup(path);
    pthread_mutex_unlock(&p->lock);
}

// ---- GGYC AppKit RunLoop & Native HUD / Menu Extensions -------------------------------------------

PWP_EXPORT void pwp_app_init(void)
{
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        [NSApp finishLaunching];
    }
}

PWP_EXPORT void pwp_app_pump(double timeout_sec)
{
    @autoreleasepool {
        NSDate *until = timeout_sec > 0
            ? [NSDate dateWithTimeIntervalSinceNow:timeout_sec]
            : [NSDate distantPast];
        NSEvent *ev = [NSApp nextEventMatchingMask:NSEventMaskAny
                                         untilDate:until
                                            inMode:NSDefaultRunLoopMode
                                           dequeue:YES];
        if (ev) {
            [NSApp sendEvent:ev];
        }
        while ((ev = [NSApp nextEventMatchingMask:NSEventMaskAny
                                        untilDate:[NSDate distantPast]
                                           inMode:NSDefaultRunLoopMode
                                          dequeue:YES]) != nil) {
            [NSApp sendEvent:ev];
        }
        [NSApp updateWindows];
    }
}

PWP_EXPORT void pwp_set_menu_state(void *handle, int height, int fps, int quality,
                                   int active_monitor, const GgycMonitorEntry *monitors,
                                   int monitor_count)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return;
    }
    pthread_mutex_lock(&p->lock);
    p->menu_height = height;
    p->menu_fps = fps;
    p->menu_quality = quality;
    p->menu_monitor = active_monitor;
    int n = monitor_count < 0 ? 0 : (monitor_count > GGYC_MAX_MONITORS ? GGYC_MAX_MONITORS : monitor_count);
    p->menu_monitor_count = n;
    if (n > 0 && monitors) {
        memcpy(p->menu_monitors, monitors, sizeof(GgycMonitorEntry) * n);
    }
    pthread_mutex_unlock(&p->lock);
}

// 主机光标形状变了。rgba 为自上而下、不预乘的 RGBA（调用返回后即可释放）。可在任意线程调用。
PWP_EXPORT void pwp_set_remote_cursor(void *handle, const uint8_t *rgba, int width, int height, int hot_x,
                                      int hot_y, int source_width_px)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p || !rgba || width <= 0 || height <= 0 || width > 256 || height > 256) {
        return;
    }
    NSBitmapImageRep *rep = [[NSBitmapImageRep alloc] initWithBitmapDataPlanes:NULL
                                                                    pixelsWide:width
                                                                    pixelsHigh:height
                                                                 bitsPerSample:8
                                                               samplesPerPixel:4
                                                                      hasAlpha:YES
                                                                      isPlanar:NO
                                                                colorSpaceName:NSDeviceRGBColorSpace
                                                                  bitmapFormat:NSBitmapFormatAlphaNonpremultiplied
                                                                   bytesPerRow:width * 4
                                                                  bitsPerPixel:32];
    if (!rep) {
        return;
    }
    memcpy(rep.bitmapData, rgba, (size_t)width * (size_t)height * 4);
    dispatch_async(dispatch_get_main_queue(), ^{
        p->remoteCursorRep = rep;
        p->remote_hot_x = hot_x;
        p->remote_hot_y = hot_y;
        p->remote_src_w = source_width_px;
        p->remoteCursor = nil;
        [p applyCursorNow];
    });
}

// 主机上的应用隐藏 / 重新显示了光标。可在任意线程调用。
PWP_EXPORT void pwp_set_remote_cursor_visible(void *handle, int visible)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return;
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        p->remote_cursor_hidden = visible ? 0 : 1;
        [p applyCursorNow];
    });
}

// 注册键鼠事件回调（在主线程、持 action_lock 调用）。传 NULL 注销，返回后不会再有回调。
PWP_EXPORT void pwp_set_input_callback(void *handle, GgycInputCallback cb, void *ctx)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return;
    }
    pthread_mutex_lock(&p->action_lock);
    p->input_cb = cb;
    p->input_ctx = ctx;
    pthread_mutex_unlock(&p->action_lock);
}

// 打开 / 关闭"控制远程电脑"。可在任意线程调用。
PWP_EXPORT void pwp_set_control_enabled(void *handle, int enabled)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return;
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        [p setControl:enabled ? YES : NO];
    });
}

PWP_EXPORT int pwp_poll_menu_action(void *handle, GgycMenuAction *out)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p || !out) {
        return 0;
    }
    pthread_mutex_lock(&p->action_lock);
    int has = 0;
    if (p->action_count > 0) {
        *out = p->action_ring[p->action_head];
        p->action_head = (p->action_head + 1) % 32;
        p->action_count--;
        has = 1;
    }
    pthread_mutex_unlock(&p->action_lock);
    return has;
}

static NSString *fmt_ms(double val)
{
    return val >= 0.0 ? [NSString stringWithFormat:@"%.1f ms", val] : @"—";
}

static NSString *fmt_loss(double val)
{
    return val >= 0.0 ? [NSString stringWithFormat:@"%.2f%%", val] : @"—";
}

// HUD 由非主线程调用，只能用线程安全的 CoreText / CoreGraphics 绘制，不能用 NSGraphicsContext、
// NSFont、NSColor、-[NSString drawAtPoint:] 等 AppKit 接口。
static CTFontRef hud_font(CGFloat size)
{
    NSDictionary *attrs = @{(__bridge id)kCTFontFamilyNameAttribute: @"PingFang SC"};
    CTFontDescriptorRef desc = CTFontDescriptorCreateWithAttributes((__bridge CFDictionaryRef)attrs);
    CTFontRef font = desc ? CTFontCreateWithFontDescriptor(desc, size, NULL) : NULL;
    if (desc) {
        CFRelease(desc);
    }
    if (font) {
        // 找不到该字体族时 CoreText 会替换成别的字体，此时改用系统 UI 字体（中文自动回退到苹方）
        NSString *family = CFBridgingRelease(CTFontCopyFamilyName(font));
        if (![family isEqualToString:@"PingFang SC"]) {
            CFRelease(font);
            font = NULL;
        }
    }
    if (!font) {
        font = CTFontCreateUIFontForLanguage(kCTFontUIFontSystem, size, NULL);
    }
    if (!font) {
        font = CTFontCreateWithName(CFSTR("Helvetica"), size, NULL);
    }
    return font;
}

static CGColorRef hud_color(CGColorSpaceRef cs, CGFloat r, CGFloat g, CGFloat b)
{
    const CGFloat comps[4] = {r, g, b, 1.0};
    return CGColorCreate(cs, comps);
}

// 在已翻转为左上原点（y 向下）的上下文里绘制一行文字：(x, top) 为文字左上角；
// align_right 非 0 时 x 为右边界。
static void hud_draw_text(CGContextRef ctx, NSString *text, CTFontRef font, CGColorRef color, CGFloat x,
                          CGFloat top, int align_right)
{
    if (!text || !font || !color) {
        return;
    }
    NSDictionary *attrs = @{
        (__bridge id)kCTFontAttributeName: (__bridge id)font,
        (__bridge id)kCTForegroundColorAttributeName: (__bridge id)color,
    };
    NSAttributedString *as = [[NSAttributedString alloc] initWithString:text attributes:attrs];
    CTLineRef line = CTLineCreateWithAttributedString((__bridge CFAttributedStringRef)as);
    if (!line) {
        return;
    }
    double w = CTLineGetTypographicBounds(line, NULL, NULL, NULL);
    CGFloat px = align_right ? x - (CGFloat)w : x;
    // 上下文的 CTM 已上下翻转，文字矩阵再翻一次字形才是正的；基线 = 顶部 + 字体 ascent
    CGContextSetTextMatrix(ctx, CGAffineTransformMakeScale(1.0, -1.0));
    CGContextSetTextPosition(ctx, px, top + CTFontGetAscent(font));
    CTLineDraw(line, ctx);
    CFRelease(line);
}

PWP_EXPORT void pwp_draw_hud(
    void *handle,
    double capture_ms,
    double encode_ms,
    double rtt_ms,
    double decode_ms,
    double cap_to_dec_ms,
    double dec_to_present_ms,
    int show_present_row,
    double rx_mbps,
    double net_loss_pct,
    double final_loss_pct,
    const float *rtt_ages_s,
    const float *rtt_vals_ms,
    int rtt_len,
    const char *profile_label_utf8)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return;
    }
    @autoreleasepool {
        int width = 276;
        int shift = show_present_row ? 20 : 0;
        int height = 272 + shift;
        size_t stride = (size_t)width * 4;
        uint8_t *buf = calloc((size_t)height, stride);
        if (!buf) {
            return;
        }
        CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
        CGContextRef ctx = CGBitmapContextCreate(
            buf, (size_t)width, (size_t)height, 8, stride, cs,
            kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Host);
        CGColorSpaceRelease(cs);
        if (!ctx) {
            free(buf);
            return;
        }

        // CoreGraphics 原点在左下，翻转为左上原点便于逐行绘制
        CGContextTranslateCTM(ctx, 0, height);
        CGContextScaleCTM(ctx, 1.0, -1.0);

        // 背景 rgba(0.06, 0.095, 0.125, 0.76)
        CGContextSetRGBFillColor(ctx, 0.06, 0.095, 0.125, 0.76);
        CGContextFillRect(ctx, CGRectMake(0, 0, width, height));

        CTFontRef font14 = hud_font(13.0);
        CTFontRef font11 = hud_font(11.0);
        CTFontRef font13 = hud_font(12.5);
        CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        CGColorRef colLabel = hud_color(srgb, 0.82, 0.86, 0.89);
        CGColorRef colValue = hud_color(srgb, 0.97, 0.98, 1.0);
        CGColorRef colMuted = hud_color(srgb, 0.70, 0.76, 0.79);
        CGColorRef colProf = hud_color(srgb, 0.94, 0.96, 1.0);
        CGColorRef colHint = hud_color(srgb, 0.56, 0.88, 0.84);

        NSArray<NSArray<NSString *> *> *rows = @[
            @[@"采集时间", fmt_ms(capture_ms)],
            @[@"编码输出", fmt_ms(encode_ms)],
            @[@"网络延迟 RTT", fmt_ms(rtt_ms)],
            @[@"解码输出", fmt_ms(decode_ms)],
            @[@"采集 → 解码", fmt_ms(cap_to_dec_ms)],
        ];
        NSMutableArray<NSArray<NSString *> *> *allRows = [rows mutableCopy];
        if (show_present_row) {
            [allRows addObject:@[@"解码 → 上屏", fmt_ms(dec_to_present_ms)]];
        }
        [allRows addObject:@[@"接收带宽", [NSString stringWithFormat:@"%.2f Mbps", rx_mbps]]];
        [allRows addObject:@[@"网络丢包", fmt_loss(net_loss_pct)]];
        [allRows addObject:@[@"重传后丢包", fmt_loss(final_loss_pct)]];

        for (NSUInteger i = 0; i < allRows.count; i++) {
            CGFloat y = 6.0 + (CGFloat)i * 20.0;
            hud_draw_text(ctx, allRows[i][0], font14, colLabel, 13, y, 0);
            hud_draw_text(ctx, allRows[i][1], font14, colValue, width - 13, y, 1);
        }

        // RTT 折线图峰度计算
        float peak = 0.0f;
        for (int i = 0; i < rtt_len; i++) {
            if (rtt_vals_ms[i] >= 0.0f && rtt_vals_ms[i] > peak) {
                peak = rtt_vals_ms[i];
            }
        }
        int ceiling = 5;
        if (peak > 1.0f) {
            int p2 = (int)pow(2.0, ceil(log2((double)peak)));
            if (p2 > ceiling) ceiling = p2;
        }

        hud_draw_text(ctx, @"RTT · 最近 30 秒", font11, colMuted, 13, 172 + shift, 0);
        NSString *ceilStr = [NSString stringWithFormat:@"0–%d ms", ceiling];
        hud_draw_text(ctx, ceilStr, font11, colMuted, width - 13, 172 + shift, 1);

        if (profile_label_utf8) {
            NSString *prof = [NSString stringWithUTF8String:profile_label_utf8];
            hud_draw_text(ctx, prof, font13, colProf, 13, 223 + shift, 0);
        }
        hud_draw_text(ctx, @"串流设置   S / 鼠标右键", font13, colHint, 13, 244 + shift, 0);

        if (font14) CFRelease(font14);
        if (font11) CFRelease(font11);
        if (font13) CFRelease(font13);
        CGColorRelease(colLabel);
        CGColorRelease(colValue);
        CGColorRelease(colMuted);
        CGColorRelease(colProf);
        CGColorRelease(colHint);
        CGColorSpaceRelease(srgb);

        // 绘制 RTT 基线与折线（CoreGraphics Y 此时是向下的）
        CGFloat left = 13.0, right = width - 13.0;
        CGFloat top = 193.0 + shift, bottom = 217.0 + shift;
        CGContextSetLineWidth(ctx, 1.0);
        CGContextSetRGBStrokeColor(ctx, 1.0, 1.0, 1.0, 0.2);
        CGContextMoveToPoint(ctx, left, bottom);
        CGContextAddLineToPoint(ctx, right, bottom);
        CGContextStrokePath(ctx);

        CGContextSetLineWidth(ctx, 2.0);
        CGContextSetLineJoin(ctx, kCGLineJoinRound);
        CGContextSetRGBStrokeColor(ctx, 0.38, 0.88, 0.83, 1.0);
        int has_prev = 0;
        float prev_age = 0.0f;
        for (int i = 0; i < rtt_len; i++) {
            float val = rtt_vals_ms[i];
            float age = rtt_ages_s[i];
            if (val < 0.0f) {
                has_prev = 0;
                continue;
            }
            CGFloat tnorm = 1.0 - fmin(fmax(age / 30.0, 0.0), 1.0);
            CGFloat x = left + tnorm * (right - left);
            CGFloat ynorm = fmin(fmax(val / (float)ceiling, 0.0), 1.0);
            CGFloat y = bottom - ynorm * (bottom - top);
            if (!has_prev || fabsf(prev_age - age) > 0.85f) {
                CGContextMoveToPoint(ctx, x, y);
            } else {
                CGContextAddLineToPoint(ctx, x, y);
            }
            has_prev = 1;
            prev_age = age;
        }
        CGContextStrokePath(ctx);

        CGContextRelease(ctx);
        pwp_set_overlay(handle, buf, width, height, (int)stride);
        free(buf);
    }
}
