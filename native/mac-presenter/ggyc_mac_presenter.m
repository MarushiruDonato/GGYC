// Native Metal presenter for the Mac viewer (replaces glimagesink).
//
// One NSWindow + CAMetalLayer. Frames reach it from two producers, both in this process:
//   * H.264: a native pull thread on an appsink after vtdec_hw. The CVPixelBuffer (IOSurface) behind the
//     decoded GstBuffer is wrapped with CVMetalTextureCache (zero copy); fallback = upload mapped NV12.
//   * HEVC: VideoToolbox callbacks hand NV12 pixel buffers to the same texture cache.
// A dedicated render thread owns a one-slot mailbox: the newest frame replaces any not-yet-rendered one,
// is drawn (YCbCr -> RGB) and presented immediately (displaySyncEnabled = NO by default).
// Per-frame presentation times come from -[MTLDrawable addPresentedHandler:].
//
// GStreamer / GLib are NOT linked: every symbol is resolved at runtime (dlsym).

#import <Cocoa/Cocoa.h>
#import <CoreMedia/CoreMedia.h>
#import "GGSessionView.h"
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
#include "ggyc_video.h"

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
    void (*gst_mini_object_unref)(gpointer);
    gpointer (*gst_object_ref)(gpointer);
    void (*gst_object_unref)(gpointer);
    int (*gst_buffer_map)(gpointer, PwpMapInfo *, int);
    void (*gst_buffer_unmap)(gpointer, PwpMapInfo *);
    gpointer (*gst_buffer_get_meta)(gpointer, size_t);
    gpointer (*gst_buffer_get_video_meta)(gpointer);
    const PwpMetaInfo *(*gst_meta_get_info)(const char *);
    gpointer (*gst_caps_get_structure)(gpointer, unsigned);
    int (*gst_structure_get_int)(gpointer, const char *, int *);
    const char *(*gst_structure_get_string)(gpointer, const char *);
    int ok;
    char missing[96];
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
    LOAD(gst_mini_object_unref);
    LOAD(gst_object_ref);
    LOAD(gst_object_unref);
    LOAD(gst_buffer_map);
    LOAD(gst_buffer_unmap);
    LOAD(gst_buffer_get_meta);
    LOAD(gst_meta_get_info);
    LOAD(gst_caps_get_structure);
    LOAD(gst_structure_get_int);
    LOAD(gst_structure_get_string);
#undef LOAD
    *(void **)&G.gst_buffer_get_video_meta = pwp_sym("gst_buffer_get_video_meta");  // optional
    G.ok = G.missing[0] == '\0';
}

// ---- Public structs (mirrored in media-mac) --------------------------------------------------
enum { PWP_CODEC_NONE = 0, PWP_CODEC_H264 = 1, PWP_CODEC_HEVC = 3 };
enum { PWP_EVENT_NONE = 0, PWP_EVENT_QUIT = 2 };
// 键鼠事件回调（主线程调用）。kind: 1 = 移动 (x, y 归一化到 0..65535)，2 = 鼠标键 (键号, 按下)，
// 3 = 滚轮 (dx, dy，单位 1/120 格)，4 = 按键 (macOS 虚拟键码, 按下)，5 = 全部抬起，6 = 特殊按键（USB HID）。
typedef void (*GgycInputCallback)(void *ctx, int32_t kind, int32_t a, int32_t b);
typedef void (*GgycFocusCallback)(void *ctx, int32_t focused);
enum { GGYC_IN_MOVE = 1, GGYC_IN_BUTTON = 2, GGYC_IN_WHEEL = 3, GGYC_IN_KEY = 4, GGYC_IN_RELEASE_ALL = 5 };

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
;

typedef struct {
    float rect[4];
    float k[2];
    float full;
    float pad;
} PwpUniforms;

// ---- Frame ----------------------------------------------------------------------------------------
@interface PwpFrame : NSObject {
@public
    int width, height;
    id<MTLTexture> tex[2];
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

// 每个会话窗口独立持有自己的 HEVC 硬解会话与参数集缓存，支持多窗口并发。
@interface PwpHevc : NSObject {
@public
    pthread_mutex_t lock;
    int lock_inited;
    VTDecompressionSessionRef session;
    CMVideoFormatDescriptionRef fmt;
    NSData *ps[3];      // VPS, SPS, PPS the current format description was built from
    NSData *cached[3];  // May arrive in separate parameter-only access units.
    atomic_int failed;  // a decode error happened: wait for the next keyframe
}
@end

static void hevc_teardown_locked(PwpHevc *h)
{
    if (!h) {
        return;
    }
    if (h->session) {
        VTDecompressionSessionWaitForAsynchronousFrames(h->session);
        VTDecompressionSessionInvalidate(h->session);
        CFRelease(h->session);
        h->session = NULL;
    }
    if (h->fmt) {
        CFRelease(h->fmt);
        h->fmt = NULL;
    }
    for (int i = 0; i < 3; i++) {
        h->ps[i] = nil;
    }
}

@implementation PwpHevc
- (instancetype)init
{
    if (!(self = [super init])) return nil;
    if (pthread_mutex_init(&lock, NULL)) return nil;
    lock_inited = 1;
    return self;
}
- (void)dealloc
{
    if (lock_inited) {
        pthread_mutex_lock(&lock);
        hevc_teardown_locked(self);
        pthread_mutex_unlock(&lock);
        pthread_mutex_destroy(&lock);
    } else {
        hevc_teardown_locked(self);
    }
}
@end

// 主线程管理：最后一个会话窗口关闭时恢复主应用菜单栏。
static NSMenu *g_saved_app_menu = nil;
static NSInteger g_presenter_count = 0;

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

@interface PwpPresenter : NSObject <NSWindowDelegate, GGSessionDelegate> {
@public
    id<MTLDevice> device;
    id<MTLCommandQueue> queue;
    id<MTLRenderPipelineState> psNV12;
    CVMetalTextureCacheRef cache;
    CAMetalLayer *layer;
    NSWindow *window;
    PwpView *view;
    GGSessionView *sessionView;
    uint32_t normal_w, normal_h;  // 普通窗口尺寸（点），读写受 lock 保护

    pthread_mutex_t lock;
    pthread_cond_t cond;
    PwpFrame *pending;
    PwpFrame *last;
    int redraw;
    int stop;
    pthread_t render_thread;
    int render_started;
    int initialized;
    atomic_int cancelled;
    atomic_int window_phase;  // 0 = queued, 1 = started, 2 = timed out
    _Atomic int active;
    _Atomic int events[16];
    _Atomic uint32_t ev_head, ev_tail;

    pthread_mutex_t ring_lock;
    PwpStat ring[PWP_STAT_RING];
    uint32_t ring_head, ring_count;
    uint64_t dec_pts[PWP_DEC_RING], dec_done[PWP_DEC_RING];  // 受 ring_lock 保护
    uint32_t dec_head, dec_count;
    PwpCounters c;
    PwpSource sources[1];
    int n_sources;
    _Atomic int src_stop;
    int fit_w, fit_h;
    int display_sync;
    int max_drawables;
    // H.264 拉取线程与 HEVC 解码回调线程共用 cache：创建纹理 / Flush / 计数都须持 cache_lock
    pthread_mutex_t cache_lock;
    uint64_t cache_flush_n;  // 受 cache_lock 保护

    // GGYC menu state & action queue
    pthread_mutex_t action_lock;
    GgycMenuAction action_ring[32];
    uint32_t action_head, action_count;

    // GGYC 键鼠控制（除 control_enabled 外只在主线程读写；回调指针受 action_lock 保护）
    _Atomic int control_enabled;
    _Atomic int fs_transition;  // 全屏切换动画进行中：渲染线程暂停上屏
    GgycInputCallback input_cb;
    void *input_ctx;
    GgycFocusCallback focus_cb;
    void *focus_ctx;
    uint32_t mod_state;  // 已上报为按下的修饰键（设备相关位）
    double wheel_acc_x, wheel_acc_y;
    PwpHevc *hevc;
    NSMenu *sessionMenu;
    BOOL menu_registered;
    NSMenuItem *controlItem, *settingsItem, *quitItem, *pinItem, *fsItem;
    int shortcut_prefix;       // 0 = Ctrl + 左 Option, 1 = Ctrl + Option + Shift
    int suppressed_chord_key;  // -1 表示没有被本地快捷键吞掉的按键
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
- (void)tearDownWindow;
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
// 本地快捷键前缀由设置决定（默认 Ctrl + 左 Option，可选 Ctrl + Option + Shift）。
// 后缀：~ 循环切屏，1~4 直达屏，Z 切换控制，S 打开设置，T 固定工具条，F 全屏，Q 退出。
- (BOOL)handleLocalChord:(NSEvent *)event
{
    PwpPresenter *p = self.presenter;
    if (!p) {
        return NO;
    }
    uint32_t dev = (uint32_t)event.modifierFlags & 0x207F;
    BOOL ctrl = (dev & 0x2001) != 0;
    BOOL lopt = (dev & 0x0020) != 0;
    BOOL ropt = (dev & 0x0040) != 0;
    BOOL shift = (dev & 0x0006) != 0;
    BOOL cmd = (dev & 0x0018) != 0;
    BOOL matched = p->shortcut_prefix == 1
        ? (ctrl && (lopt || ropt) && shift && !cmd)
        : (ctrl && lopt && !ropt && !shift && !cmd);
    if (!matched) {
        return NO;
    }
    // 先按住普通键、再按前缀时只有连发：它的按下已经发给主机，抬起也要照常发。
    // 没在控制时直接吃掉，否则会反复触发菜单里的同名快捷键
    if (event.isARepeat && event.keyCode != p->suppressed_chord_key) {
        return ![self ggycControlling];
    }
    switch (event.keyCode) {
    case 0x32:  // ` / ~
        if (!event.isARepeat) {
            [p releaseAllInput];
            [p->sessionView cycleMonitor];
        }
        p->suppressed_chord_key = event.keyCode;
        return YES;
    case 0x12:  // 1
    case 0x13:  // 2
    case 0x14:  // 3
    case 0x15: { // 4
        if (!event.isARepeat) {
            int slot = event.keyCode == 0x12 ? 0 : event.keyCode == 0x13 ? 1 : event.keyCode == 0x14 ? 2 : 3;
            [p releaseAllInput];
            [p->sessionView selectMonitorSlot:slot];
        }
        p->suppressed_chord_key = event.keyCode;
        return YES;
    }
    case 0x06:  // Z
        if (!event.isARepeat) {
            [p setControl:!atomic_load(&p->control_enabled)];
        }
        p->suppressed_chord_key = event.keyCode;
        return YES;
    case 0x01:  // S
        if (!event.isARepeat) {
            [p releaseAllInput];
            [p showSettingsMenuAt:NSMakePoint(self.bounds.size.width * 0.5, self.bounds.size.height * 0.5)];
        }
        p->suppressed_chord_key = event.keyCode;
        return YES;
    case 0x11:  // T
        if (!event.isARepeat) {
            [p releaseAllInput];
            [p->sessionView togglePin];
        }
        p->suppressed_chord_key = event.keyCode;
        return YES;
    case 0x03:  // F
        if (!event.isARepeat) {
            [p releaseAllInput];
            [p toggleFS];
        }
        p->suppressed_chord_key = event.keyCode;
        return YES;
    case 0x0C:  // Q
        [p releaseAllInput];
        [p pushEvent:PWP_EVENT_QUIT];
        p->suppressed_chord_key = event.keyCode;
        return YES;
    default:
        return NO;
    }
}
// 快捷键已经用掉的那个键：先松开修饰键时，它的连发不能发给主机，否则抬起被吞掉后主机端会卡键。
// 重新按下说明上次的抬起没有送到（例如被弹出的菜单收走），从这次起照常转发。
- (BOOL)swallowSuppressedKey:(NSEvent *)event
{
    PwpPresenter *p = self.presenter;
    if (!p || event.keyCode != p->suppressed_chord_key) {
        return NO;
    }
    if (event.isARepeat) {
        return YES;
    }
    p->suppressed_chord_key = -1;
    return NO;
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
    if ([self handleLocalChord:event] || [self swallowSuppressedKey:event]) {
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
    if ([self handleLocalChord:event] || [self swallowSuppressedKey:event]) {
        return;
    }
    if ([self ggycControlling]) {
        [self forwardKeyDown:event];
        return;
    }
    NSString *chars = event.charactersIgnoringModifiers;
    if (chars.length == 1 && [chars.lowercaseString isEqualToString:@"s"] &&
        !(event.modifierFlags & (NSEventModifierFlagCommand | NSEventModifierFlagControl))) {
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
    PwpPresenter *p = self.presenter;
    if (p && event.keyCode == p->suppressed_chord_key) {
        p->suppressed_chord_key = -1;
        return;
    }
    if ([self ggycControlling]) {
        [p emitInput:GGYC_IN_KEY a:event.keyCode b:0];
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
    // 只上报这次真正按下的键，和之前上报过的键的抬起。本地快捷键、切换焦点会清空 mod_state，
    // 那时手指还按着的键不能在松开其中一个时被当成新按下的发给主机。
    uint32_t now = (uint32_t)event.modifierFlags & 0x207F;
    for (size_t i = 0; i < sizeof(mods) / sizeof(mods[0]); i++) {
        uint32_t mask = mods[i].mask;
        if ((p->mod_state & mask) && !(now & mask)) {
            p->mod_state &= ~mask;
            [p emitInput:GGYC_IN_KEY a:mods[i].keycode b:0];
        } else if (!(p->mod_state & mask) && (now & mask) && mods[i].keycode == event.keyCode) {
            p->mod_state |= mask;
            [p emitInput:GGYC_IN_KEY a:mods[i].keycode b:1];
        }
    }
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

- (instancetype)init
{
    if (!(self = [super init])) return nil;
    if (pthread_mutex_init(&lock, NULL)) return nil;
    initialized = 1;
    if (pthread_cond_init(&cond, NULL)) return nil;
    initialized = 2;
    if (pthread_mutex_init(&ring_lock, NULL)) return nil;
    initialized = 3;
    if (pthread_mutex_init(&action_lock, NULL)) return nil;
    initialized = 4;
    if (pthread_mutex_init(&cache_lock, NULL)) return nil;
    initialized = 5;
    hevc = [PwpHevc new];
    if (!hevc) return nil;
    suppressed_chord_key = -1;
    return self;
}

- (void)dealloc
{
    // Render completions and queued blocks retain self. Destroy the locks only
    // after they and the last producer have released their references.
    if (cache) CFRelease(cache);
    if (initialized >= 5) pthread_mutex_destroy(&cache_lock);
    if (initialized >= 4) pthread_mutex_destroy(&action_lock);
    if (initialized >= 3) pthread_mutex_destroy(&ring_lock);
    if (initialized >= 2) pthread_cond_destroy(&cond);
    if (initialized >= 1) pthread_mutex_destroy(&lock);
}

- (void)tearDownWindow
{
    if (keyMonitor) {
        [NSEvent removeMonitor:keyMonitor];
        keyMonitor = nil;
    }
    [sessionView invalidate];
    sessionView = nil;
    view.presenter = nil;
    window.delegate = nil;
    [window orderOut:nil];
    [window close];
    if (menu_registered) {
        menu_registered = NO;
        g_presenter_count--;
        if (g_presenter_count <= 0) {
            [NSApp setMainMenu:g_saved_app_menu];
            g_saved_app_menu = nil;
            g_presenter_count = 0;
        } else if (sessionMenu && NSApp.mainMenu == sessionMenu) {
            [NSApp setMainMenu:g_saved_app_menu];
        }
    }
    sessionMenu = nil;
    window = nil;
    view = nil;
    controlItem = settingsItem = quitItem = pinItem = fsItem = nil;
    blankCursor = remoteCursor = nil;
    remoteCursorRep = nil;
}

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
    return sessionView.streaming && atomic_load(&control_enabled) && window.isKeyWindow;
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

- (void)emitFocus:(int)focused
{
    pthread_mutex_lock(&action_lock);
    if (focus_cb) {
        focus_cb(focus_ctx, focused);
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
    if (NSPointInRect(m, view.bounds) && ![sessionView overControls:m]) {
        NSCursor *cursor = [self cursorForViewWidth:[view videoWidthPoints]];
        [(cursor ?: [NSCursor arrowCursor]) set];
    }
}

- (void)refreshControlUI
{
    BOOL on = atomic_load(&control_enabled) != 0;
    controlItem.state = on ? NSControlStateValueOn : NSControlStateValueOff;
    sessionView.control = on;
    [window invalidateCursorRectsForView:view];
}

- (void)setControl:(BOOL)on
{
    if (!sessionView.streaming) return;
    atomic_store(&control_enabled, on ? 1 : 0);
    [self releaseAllInput];
    [self refreshControlUI];
    // 通知会话：控制时由本地绘制光标，仅观看时让主机把光标画进视频
    [self pushMenuAction:(GgycMenuAction){GGControl, on ? 1 : 0, 0, 0}];
}

- (void)toggleControlAction:(id)sender
{
    [self setControl:!atomic_load(&control_enabled)];
}

// ---- 全屏保护 ----
// 全屏后不透明的 Metal 图层会被系统直接送显（不再经过合成）。实测进入全屏 8~15 秒后 WindowServer 卡死并被
// 看门狗杀掉（整个桌面会话被登出），根因见 render: 里提交顺序的说明。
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
    [self refreshControlUI];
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
    [self refreshControlUI];
    [self requestRedraw];
}

- (void)windowDidFailToExitFullScreen:(NSWindow *)w
{
    atomic_store(&fs_transition, 0);
    [self refreshControlUI];
    [self requestRedraw];
}

- (void)windowDidResignKey:(NSNotification *)note
{
    // 窗口失去焦点后收不到按键抬起，先让主机把所有键都抬起来
    suppressed_chord_key = -1;
    [self releaseAllInput];
    [self emitFocus:0];
    [window invalidateCursorRectsForView:view];
}

- (void)windowDidBecomeKey:(NSNotification *)note
{
    if (sessionMenu) {
        [NSApp setMainMenu:sessionMenu];
    }
    [self emitFocus:1];
    [window invalidateCursorRectsForView:view];
}

- (BOOL)windowShouldClose:(NSWindow *)sender
{
    [self pushEvent:PWP_EVENT_QUIT];
    [window orderOut:nil];
    return NO;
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

- (void)sendShortcut:(NSArray<NSNumber *> *)keys
{
    if (![self controlling]) return;
    [self releaseAllInput];
    for (NSNumber *key in keys) [self emitInput:6 a:key.intValue b:1];
    for (NSNumber *key in keys.reverseObjectEnumerator) [self emitInput:6 a:key.intValue b:0];
}

- (void)showSettingsMenuAt:(NSPoint)loc
{
    [sessionView showQualityAt:loc];
}

- (void)windowDidResize:(NSNotification *)notification { [self rememberSize]; }

- (void)rememberSize
{
    if (window.isMiniaturized || atomic_load(&fs_transition) ||
        (window.styleMask & NSWindowStyleMaskFullScreen)) return;
    NSSize size = window.contentView.bounds.size;
    if (size.width < 1 || size.height < 1) return;
    pthread_mutex_lock(&lock);
    normal_w = (uint32_t)lround(size.width);
    normal_h = (uint32_t)lround(size.height);
    pthread_mutex_unlock(&lock);
}

- (void)quitAction:(id)sender
{
    [self pushEvent:PWP_EVENT_QUIT];
    [self pushMenuAction:(GgycMenuAction){GGQuit, 0, 0, 0}];
}

- (void)settingsAction:(id)sender
{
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
    MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
    d.vertexFunction = vs;
    d.fragmentFunction = [lib newFunctionWithName:@"fs_nv12"];
    d.colorAttachments[0].pixelFormat = MTLPixelFormatBGRA8Unorm;
    psNV12 = [device newRenderPipelineStateWithDescriptor:d error:&err];
    if (!psNV12) {
        pwp_set_error([NSString stringWithFormat:@"pipeline failed: %@", err].UTF8String);
        return NO;
    }
    return YES;
}

- (void)pinAction:(id)sender
{
    [sessionView togglePin];
}

- (void)refreshMenuShortcuts
{
    NSEventModifierFlags chord = shortcut_prefix == 1
        ? (NSEventModifierFlagControl | NSEventModifierFlagOption | NSEventModifierFlagShift)
        : (NSEventModifierFlagControl | NSEventModifierFlagOption);
    for (NSMenuItem *item in @[controlItem ?: [NSNull null], settingsItem ?: [NSNull null],
                               quitItem ?: [NSNull null], pinItem ?: [NSNull null], fsItem ?: [NSNull null]]) {
        if ([item isKindOfClass:NSMenuItem.class]) {
            item.keyEquivalentModifierMask = chord;
        }
    }
}

- (void)buildMenu
{
    NSMenu *bar = [NSMenu new];
    NSMenuItem *appItem = [NSMenuItem new];
    [bar addItem:appItem];
    NSMenu *appMenu = [NSMenu new];
    // 不给菜单绑定裸 S 键：菜单快捷键会吞掉所有 s 按键（M2 转发键盘时会冲突）。
    // 视频窗口里按 S 打开设置由 PwpView keyDown 处理。
    // 这里的快捷键只用于显示：实际由 PwpView 的 handleLocalChord 先处理（并区分左右 Option）。
    controlItem = [[NSMenuItem alloc] initWithTitle:@"控制远程电脑" action:@selector(toggleControlAction:)
                                      keyEquivalent:@"z"];
    controlItem.target = self;
    [appMenu addItem:controlItem];
    settingsItem = [[NSMenuItem alloc] initWithTitle:@"串流设置" action:@selector(settingsAction:)
                                               keyEquivalent:@"s"];
    settingsItem.target = self;
    [appMenu addItem:settingsItem];
    quitItem = [[NSMenuItem alloc] initWithTitle:@"断开连接" action:@selector(quitAction:)
                                           keyEquivalent:@"q"];
    quitItem.target = self;
    [appMenu addItem:quitItem];
    appItem.submenu = appMenu;
    NSMenuItem *viewItem = [NSMenuItem new];
    [bar addItem:viewItem];
    NSMenu *viewMenu = [[NSMenu alloc] initWithTitle:@"显示"];
    fsItem = [[NSMenuItem alloc] initWithTitle:@"切换全屏" action:@selector(toggleFullScreen:)
                                         keyEquivalent:@"f"];
    pinItem = [[NSMenuItem alloc] initWithTitle:@"固定或取消固定工具条" action:@selector(pinAction:)
                                          keyEquivalent:@"t"];
    pinItem.target = self;
    [viewMenu addItem:pinItem];
    [viewMenu addItem:fsItem];
    viewItem.submenu = viewMenu;
    [self refreshMenuShortcuts];
    sessionMenu = bar;
}

// Main thread only.
- (void)createWindow:(const char *)title
{
    [NSApplication sharedApplication];
    [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
    if (g_presenter_count == 0) {
        g_saved_app_menu = NSApp.mainMenu;
    }
    g_presenter_count++;
    menu_registered = YES;
    [self buildMenu];
    [NSApp setMainMenu:sessionMenu];
    NSScreen *screen = NSScreen.mainScreen;
    for (NSScreen *candidate in NSScreen.screens) {
        if (NSPointInRect(NSEvent.mouseLocation, candidate.frame)) { screen = candidate; break; }
    }
    NSRect work = screen.visibleFrame;
    CGFloat w = normal_w ?: 1120, h = normal_h ?: 630;
    CGFloat scale = MIN(1, MIN(work.size.width/w, (work.size.height-40)/h));
    NSRect rect = NSMakeRect(0, 0, MAX(440,round(w*scale)), MAX(270,round(h*scale)));
    window = [[NSWindow alloc] initWithContentRect:rect
                                         styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                                                   NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskResizable
                                           backing:NSBackingStoreBuffered
                                             defer:NO];
    baseTitle = [NSString stringWithUTF8String:title ? title : "GGYC"];
    window.appearance = [NSAppearance appearanceNamed:NSAppearanceNameAqua];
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
    window.contentMinSize = NSMakeSize(440, 270);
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
    sessionView = [[GGSessionView alloc] initWithVideo:view name:baseTitle];
    sessionView.delegate = self;
    window.contentView = sessionView;
    NSInteger offset = (g_presenter_count - 1) % 6;
    CGFloat ox = round(NSMidX(work) - NSWidth(window.frame) / 2) + offset * 28.0;
    CGFloat oy = round(NSMidY(work) - NSHeight(window.frame) / 2) - offset * 28.0;
    ox = MAX(NSMinX(work), MIN(NSMaxX(work) - NSWidth(window.frame), ox));
    oy = MAX(NSMinY(work), MIN(NSMaxY(work) - NSHeight(window.frame), oy));
    [window setFrameOrigin:NSMakePoint(ox, oy)];
    [self rememberSize];
    if (atomic_load(&cancelled)) return;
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
}

- (void)fitWindowToVideo:(int)w height:(int)h
{
    // Main thread only.
    if (!window || w <= 0 || h <= 0 || atomic_load(&cancelled)) return;
    // 窗口尺寸独立于串流档位，按视频实际比例放置角标。
    sessionView.videoSize = NSMakeSize(w,h);
}


// ---- Rendering (render thread) ----------------------------------------------------------------------
- (void)encodeFrame:(PwpFrame *)f target:(id<MTLTexture>)target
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
        [enc setRenderPipelineState:psNV12];
        [enc setVertexBytes:&u length:sizeof(u) atIndex:0];
        [enc setFragmentBytes:&u length:sizeof(u) atIndex:0];
        for (int i = 0; i < 2; i++) {
            [enc setFragmentTexture:f->tex[i] atIndex:i];
        }
        [enc drawPrimitives:MTLPrimitiveTypeTriangleStrip vertexStart:0 vertexCount:4];

        [enc endEncoding];
    }
}

- (void)render:(PwpFrame *)f
{
    @autoreleasepool {
        if (atomic_load(&fs_transition)) {
            return;
        }
        id<CAMetalDrawable> drawable = [layer nextDrawable];
        if (!drawable) {
            pthread_mutex_lock(&lock);
            c.no_drawable++;
            pthread_mutex_unlock(&lock);
            return;
        }
        // Match this drawable exactly even when the main thread resizes the next one.
        id<MTLTexture> target = drawable.texture;
        CGSize ds = CGSizeMake(target.width, target.height);
        id<MTLCommandBuffer> cb = [queue commandBuffer];
        if (!cb || ds.width < 1 || ds.height < 1) return;
        [self encodeFrame:f target:target size:ds cb:cb];
        // 必须等命令缓冲被调度后再 present。立即 present 会让全屏显示管线先占
        // 住这张表面，提交卡在内核驱动并拖死 WindowServer（2026-12-06 实测）。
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
        [cb waitUntilScheduled];
        [drawable present];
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
    // A codec switch can race the texture upload after the first active check.
    if (stop || f->codec != atomic_load(&active)) {
        c.inactive_dropped++;
        pthread_mutex_unlock(&lock);
        return;
    }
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
    int ok = r0 == kCVReturnSuccess && r1 == kCVReturnSuccess && *t0 && *t1 &&
             CVMetalTextureGetTexture(*t0) && CVMetalTextureGetTexture(*t1);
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
    if (!st) return nil;
    int w = 0, h = 0;
    G.gst_structure_get_int(st, "width", &w);
    G.gst_structure_get_int(st, "height", &h);
    const char *fmt = G.gst_structure_get_string(st, "format");
    // The Rust pipeline negotiates NV12 only.
    if (!fmt || strcmp(fmt, "NV12") || w <= 0 || h <= 0 || w > 16384 || h > 16384) {
        pwp_set_error("unsupported NV12 geometry or format");
        return nil;
    }
    PwpFrame *f = [PwpFrame new];
    f->width = w;
    f->height = h;
    f->codec = codec;
    f->pts = ((PwpBuffer *)buf)->pts;
    f->decode_done_ns = done_ns;
    int full = 0;
    parse_colorimetry(G.gst_structure_get_string(st, "colorimetry"), &f->kr, &f->kb, &full);

    const PwpMetaInfo *info = G.gst_meta_get_info("GstCoreVideoMeta");
    const PwpCoreVideoMeta *meta = info ? G.gst_buffer_get_meta(buf, info->api) : NULL;
    CVPixelBufferRef pb = (CVPixelBufferRef)pwp_pixel_buffer(info, meta);
    pthread_mutex_lock(&p->lock);
    p->c.cv_meta_found = pb ? 1 : -1;
    pthread_mutex_unlock(&p->lock);
    if (pb && CVPixelBufferGetIOSurface(pb) && CVPixelBufferGetPlaneCount(pb) == 2 &&
        CVPixelBufferGetWidth(pb) == (size_t)w && CVPixelBufferGetHeight(pb) == (size_t)h &&
        (CVPixelBufferGetPixelFormatType(pb) == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
         CVPixelBufferGetPixelFormatType(pb) == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange)) {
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

    // Fallback: upload the mapped planes (one CPU copy into shared Metal textures).
    PwpMapInfo mi = {0};
    if (!G.gst_buffer_map(buf, &mi, 1 /*READ*/)) {
        return nil;
    }
    // Default NV12 layout follows GstVideoInfo: 4-byte row alignment,
    // chroma starts after an even number of luma rows.
    int row = (w + 3) & ~3;
    int cw = (w + 1) / 2, ch = (h + 1) / 2;
    size_t off[2] = {0, (size_t)row * (size_t)(2 * ch)};
    int stride[2] = {row, row};
    PwpVideoMeta *vm = G.gst_buffer_get_video_meta ? G.gst_buffer_get_video_meta(buf) : NULL;
    if (vm) {
        if (vm->n_planes != 2 || vm->width != (unsigned)w || vm->height != (unsigned)h) {
            G.gst_buffer_unmap(buf, &mi);
            return nil;
        }
        for (int i = 0; i < 2; i++) {
            off[i] = vm->offset[i];
            stride[i] = vm->stride[i];
        }
    }
    if (!mi.data || !pwp_plane_fits(mi.size, off[0], stride[0], w, h) ||
        !pwp_plane_fits(mi.size, off[1], stride[1], 2 * cw, ch)) {
        G.gst_buffer_unmap(buf, &mi);
        return nil;
    }
    f->full = (float)full;
    f->tex[0] = make_tex(p->device, MTLPixelFormatR8Unorm, w, h);
    f->tex[1] = make_tex(p->device, MTLPixelFormatRG8Unorm, cw, ch);
    if (!f->tex[0] || !f->tex[1]) {
        G.gst_buffer_unmap(buf, &mi);
        return nil;
    }
    [f->tex[0] replaceRegion:MTLRegionMake2D(0, 0, w, h) mipmapLevel:0 withBytes:mi.data + off[0] bytesPerRow:stride[0]];
    [f->tex[1] replaceRegion:MTLRegionMake2D(0, 0, cw, ch) mipmapLevel:0 withBytes:mi.data + off[1] bytesPerRow:stride[1]];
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

static void hevc_output(void *refcon, void *frame_refcon, OSStatus status, VTDecodeInfoFlags info,
                        CVImageBufferRef image, CMTime pts_time, CMTime duration)
{
    (void)info; (void)pts_time; (void)duration;
    uint64_t done = pwp_now_ns();
    uint64_t pts = (uint64_t)(uintptr_t)frame_refcon;
    PwpPresenter *p = (__bridge PwpPresenter *)refcon;
    if (!p || !p->hevc) {
        return;
    }
    PwpHevc *h = p->hevc;
    if (status != noErr || !image) {
        atomic_store(&h->failed, 1);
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
            atomic_store(&h->failed, 1);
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
static int hevc_configure_locked(PwpPresenter *p, NSData *vps, NSData *sps, NSData *pps)
{
    PwpHevc *h = p->hevc;
    if (h->session && [h->ps[0] isEqualToData:vps] && [h->ps[1] isEqualToData:sps] &&
        [h->ps[2] isEqualToData:pps]) {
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
    if (h->session && VTDecompressionSessionCanAcceptFormatDescription(h->session, fmt)) {
        if (h->fmt) {
            CFRelease(h->fmt);
        }
        h->fmt = fmt;
    } else {
        hevc_teardown_locked(h);
        NSDictionary *spec = @{(id)kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder : @YES};
        NSDictionary *attrs = @{
            (id)kCVPixelBufferPixelFormatTypeKey : @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
            (id)kCVPixelBufferMetalCompatibilityKey : @YES,
            (id)kCVPixelBufferIOSurfacePropertiesKey : @{},
        };
        VTDecompressionOutputCallbackRecord cb = {hevc_output, (__bridge void *)p};
        VTDecompressionSessionRef session = NULL;
        st = VTDecompressionSessionCreate(NULL, fmt, (__bridge CFDictionaryRef)spec,
                                          (__bridge CFDictionaryRef)attrs, &cb, &session);
        if (st != noErr || !session) {
            CFRelease(fmt);
            pwp_set_error("VideoToolbox HEVC session creation failed");
            return -1;
        }
        VTSessionSetProperty(session, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
        h->session = session;
        h->fmt = fmt;
    }
    h->ps[0] = vps;
    h->ps[1] = sps;
    h->ps[2] = pps;
    return 0;
}

PWP_EXPORT int pwp_hevc_supported(void)
{
    return VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) ? 1 : 0;
}

// Decodes one Annex-B access unit. Returns 0 = submitted, 1 = cannot decode until the next keyframe,
// 2 = parameter sets only (no decoded frame), -1 = error (see pwp_last_error).
static int hevc_decode(void *handle, const uint8_t *data, size_t len, uint64_t pts, int is_keyframe)
{
    if (!handle || !data || len < 5 || len > 16 * 1024 * 1024 || pts > INT64_MAX) {
        pwp_set_error("invalid HEVC access unit");
        return -1;
    }
    NSData *ps[3] = {nil, nil, nil};
    // A 3-byte start code grows by one byte. Every NAL has at least two header bytes.
    uint8_t *out = malloc(len + len / 5 + 1);
    if (!out) {
        return -1;
    }
    size_t out_len = 0, i = 0, nal_start = 0, n_vcl = 0;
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
                if (n < 2) {
                    free(out);
                    pwp_set_error("truncated HEVC NAL");
                    return -1;
                }
                int type = (nal[0] >> 1) & 0x3f;
                if (type >= 32 && type <= 34) {
                    ps[type - 32] = [NSData dataWithBytes:nal length:n];
                } else if (type < 32) {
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
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    PwpHevc *h = p ? p->hevc : nil;
    if (!h) {
        free(out);
        return -1;
    }
    pthread_mutex_lock(&h->lock);
    for (int j = 0; j < 3; ++j) {
        if (ps[j]) h->cached[j] = ps[j];
        ps[j] = h->cached[j];
    }
    if (!n_vcl) {
        pthread_mutex_unlock(&h->lock);
        free(out);
        return have_nal ? 2 : 1;
    }
    if (is_keyframe) atomic_store(&h->failed, 0);
    if (atomic_load(&h->failed) || !ps[0] || !ps[1] || !ps[2]) {
        pthread_mutex_unlock(&h->lock);
        free(out);
        return 1;
    }
    if (hevc_configure_locked(p, ps[0], ps[1], ps[2]) != 0) {
        pthread_mutex_unlock(&h->lock);
        free(out);
        return -1;
    }
    CMBlockBufferRef bb = NULL;
    OSStatus st = CMBlockBufferCreateWithMemoryBlock(NULL, out, out_len, kCFAllocatorMalloc, NULL, 0, out_len, 0, &bb);
    if (st != noErr || !bb) {
        pthread_mutex_unlock(&h->lock);
        free(out);
        return -1;
    }
    CMSampleTimingInfo timing = {kCMTimeInvalid, CMTimeMake((int64_t)pts, 1000000000), kCMTimeInvalid};
    CMSampleBufferRef sb = NULL;
    st = CMSampleBufferCreateReady(NULL, bb, h->fmt, 1, 1, &timing, 1, &out_len, &sb);
    CFRelease(bb);  // the block buffer owns `out` now
    if (st != noErr || !sb) {
        pthread_mutex_unlock(&h->lock);
        return -1;
    }
    st = VTDecompressionSessionDecodeFrame(h->session, sb, kVTDecodeFrame_EnableAsynchronousDecompression,
                                           (void *)(uintptr_t)pts, NULL);
    CFRelease(sb);
    int rc = 0;
    if (st != noErr) {
        // typically kVTInvalidSessionErr after sleep or a GPU switch: start over at the next keyframe
        hevc_teardown_locked(h);
        atomic_store(&h->failed, 1);
        rc = 1;
    }
    pthread_mutex_unlock(&h->lock);
    return rc;
}

PWP_EXPORT int pwp_hevc_decode(void *handle, const uint8_t *data, size_t len, uint64_t pts, int is_keyframe)
{
    @autoreleasepool {
        return hevc_decode(handle, data, len, pts, is_keyframe);
    }
}

static void hevc_shutdown(PwpPresenter *p)
{
    PwpHevc *h = p ? p->hevc : nil;
    if (!h) {
        return;
    }
    pthread_mutex_lock(&h->lock);
    hevc_teardown_locked(h);
    for (int i = 0; i < 3; ++i) h->cached[i] = nil;
    atomic_store(&h->failed, 0);
    pthread_mutex_unlock(&h->lock);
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

static void *create_presenter(int display_sync, int drawables, const char *title, uint32_t w, uint32_t h, int control)
{
    pthread_once(&g_resolve_once, pwp_resolve_once);
    if (!G.ok) {
        char m[160];
        snprintf(m, sizeof(m), "GStreamer symbol missing: %s", G.missing);
        pwp_set_error(m);
        return NULL;
    }
    PwpPresenter *p = [PwpPresenter new];
    if (!p) {
        pwp_set_error("presenter synchronization init failed");
        return NULL;
    }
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
    p->normal_w = w;
    p->normal_h = h;
    atomic_store(&p->control_enabled, control);
    p->display_sync = display_sync;
    p->max_drawables = drawables < 2 ? 2 : (drawables > 3 ? 3 : drawables);
    atomic_store(&p->active, PWP_CODEC_H264);
    NSString *t = title ? [NSString stringWithUTF8String:title] : @"GGYC";
    if ([NSThread isMainThread]) {
        [p createWindow:t.UTF8String];
    } else {
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __weak PwpPresenter *weakPresenter = p;
        dispatch_async(dispatch_get_main_queue(), ^{
            PwpPresenter *owner = weakPresenter;
            int queued = 0;
            if (owner && atomic_compare_exchange_strong(&owner->window_phase, &queued, 1)) {
                [owner createWindow:t.UTF8String];
                if (atomic_load(&owner->cancelled)) [owner tearDownWindow];
            }
            dispatch_semaphore_signal(sem);
        });
        if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC)) != 0) {
            atomic_store(&p->cancelled, 1);
            // Covers a timeout racing with completion of createWindow. Do not
            // retain an unstarted presenter indefinitely on a stalled main queue.
            if (atomic_exchange(&p->window_phase, 2) == 1)
                dispatch_async(dispatch_get_main_queue(), ^{ [p tearDownWindow]; });
            pwp_set_error("window creation timed out");
            return NULL;
        }
    }
    if (!p->window || !p->layer ||
        pthread_create(&p->render_thread, NULL, render_thread_main, (__bridge void *)p) != 0) {
        atomic_store(&p->cancelled, 1);
        pwp_set_error("window or render thread creation failed");
        if ([NSThread isMainThread]) [p tearDownWindow];
        else dispatch_async(dispatch_get_main_queue(), ^{ [p tearDownWindow]; });
        return NULL;
    }
    p->render_started = 1;
    return (void *)CFBridgingRetain(p);
}

PWP_EXPORT void *pwp_create(int display_sync, int drawables, const char *title, uint32_t w, uint32_t h, int control)
{
    @autoreleasepool {
        return create_presenter(display_sync, drawables, title, w, h, control);
    }
}

PWP_EXPORT int pwp_attach_sink(void *handle, void *appsink, int codec)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p || !appsink || p->n_sources || codec != PWP_CODEC_H264 || atomic_load(&p->cancelled)) {
        return -1;
    }
    // 旧解码器已由 pwp_stop_sources 完全停止。新一轮不能沿用旧帧、时间戳或操作。
    atomic_store(&p->src_stop, 0);
    pthread_mutex_lock(&p->lock);
    p->last = p->pending = nil;
    p->c.video_w = p->c.video_h = 0;
    pthread_mutex_unlock(&p->lock);
    pthread_mutex_lock(&p->ring_lock);
    p->dec_count = p->ring_count = 0;
    pthread_mutex_unlock(&p->ring_lock);
    pthread_mutex_lock(&p->action_lock);
    p->action_count = 0;
    pthread_mutex_unlock(&p->action_lock);
    [p pushMenuAction:(GgycMenuAction){GGControl,atomic_load(&p->control_enabled),0,0}];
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
    hevc_shutdown(p);  // waits for decodes in flight, so no output callback runs after this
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
    atomic_store(&p->cancelled, 1);
    pwp_stop_sources(handle);
    pthread_mutex_lock(&p->lock);
    p->stop = 1;
    pthread_cond_signal(&p->cond);
    pthread_mutex_unlock(&p->lock);
    if (p->render_started) {
        pthread_join(p->render_thread, NULL);
    }
    if ([NSThread isMainThread]) {
        [p tearDownWindow];
    } else {
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        dispatch_async(dispatch_get_main_queue(), ^{
            [p tearDownWindow];
            dispatch_semaphore_signal(sem);
        });
        dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC));
    }
    pthread_mutex_lock(&p->lock);
    p->pending = nil;
    p->last = nil;
    pthread_mutex_unlock(&p->lock);
    CFBridgingRelease(handle);
}

PWP_EXPORT void pwp_set_active(void *handle, int codec)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p || (codec != PWP_CODEC_H264 && codec != PWP_CODEC_HEVC)) {
        return;
    }
    pthread_mutex_lock(&p->lock);
    atomic_store(&p->active, codec);
    if (p->pending && p->pending->codec != codec) {
        p->pending = nil;
        p->c.inactive_dropped++;
    }
    pthread_mutex_unlock(&p->lock);
}

PWP_EXPORT int pwp_poll_event(void *handle)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    return p ? [p popEvent] : 0;
}

PWP_EXPORT int pwp_drain_stats(void *handle, void *out, int max)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p || !out || max <= 0) {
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

PWP_EXPORT int pwp_stat_size(void) { return (int)sizeof(PwpStat); }
PWP_EXPORT uint64_t pwp_now(void) { return pwp_now_ns(); }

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

// 立即复制 Rust 的临时缓冲。AppKit 更新按发送顺序在主线程执行。
PWP_EXPORT void pwp_update_ui(void *handle, const uint8_t *bytes, size_t len)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p || !bytes || !len) return;
    @autoreleasepool {
        NSData *data = [NSData dataWithBytes:bytes length:len];
        NSDictionary *update = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
        if (![update isKindOfClass:NSDictionary.class]) return;
        dispatch_async(dispatch_get_main_queue(), ^{
            if (atomic_load(&p->cancelled)) return;
            if (update[@"close"]) [p->window orderOut:nil];
            else if (update[@"activate"]) {
                if (p->window.miniaturized) [p->window deminiaturize:nil];
                [p->window makeKeyAndOrderFront:nil];
                [NSApp activateIgnoringOtherApps:YES];
            } else {
                if (update[@"shortcutPrefix"]) {
                    p->shortcut_prefix = [update[@"shortcutPrefix"] intValue];
                    [p refreshMenuShortcuts];
                }
                // 恢复画面期间不再转发键鼠，先释放已经按下的键。
                if (update[@"stage"] && p->sessionView.streaming) [p releaseAllInput];
                [p->sessionView apply:update];
            }
        });
    }
}

PWP_EXPORT void pwp_window_size(void *handle, uint32_t *w, uint32_t *h)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    pthread_mutex_lock(&p->lock);
    *w = p->normal_w;
    *h = p->normal_h;
    pthread_mutex_unlock(&p->lock);
}

// 主机光标形状变了。rgba 为自上而下、不预乘的 RGBA（调用返回后即可释放）。可在任意线程调用。
PWP_EXPORT void pwp_set_remote_cursor(void *handle, const uint8_t *rgba, size_t len, int width, int height, int hot_x,
                                      int hot_y, int source_width_px)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p || !rgba || width <= 0 || height <= 0 || width > 256 || height > 256 ||
        len != (size_t)width * height * 4 || hot_x < 0 || hot_x >= width ||
        hot_y < 0 || hot_y >= height || source_width_px < 1) {
        return;
    }
    @autoreleasepool {
        NSData *pixels = [NSData dataWithBytes:rgba length:len];
        if (!pixels) return;
        dispatch_async(dispatch_get_main_queue(), ^{
            if (atomic_load(&p->cancelled)) return;
            NSBitmapImageRep *rep = [[NSBitmapImageRep alloc]
                initWithBitmapDataPlanes:NULL pixelsWide:width pixelsHigh:height
                bitsPerSample:8 samplesPerPixel:4 hasAlpha:YES isPlanar:NO
                colorSpaceName:NSDeviceRGBColorSpace bitmapFormat:NSBitmapFormatAlphaNonpremultiplied
                bytesPerRow:width * 4 bitsPerPixel:32];
            if (!rep.bitmapData) return;
            memcpy(rep.bitmapData, pixels.bytes, len);
            p->remoteCursorRep = rep;
            p->remote_hot_x = hot_x;
            p->remote_hot_y = hot_y;
            p->remote_src_w = source_width_px;
            p->remoteCursor = nil;
            [p->sessionView setRemoteCursor:rep hotX:hot_x hotY:hot_y sourceWidth:source_width_px];
            [p applyCursorNow];
        });
    }
}

// 主机上的应用隐藏 / 重新显示了光标。可在任意线程调用。
PWP_EXPORT void pwp_set_remote_cursor_visible(void *handle, int visible)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return;
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        if (atomic_load(&p->cancelled)) return;
        p->remote_cursor_hidden = visible ? 0 : 1;
        [p->sessionView setRemoteCursorVisible:visible != 0];
        [p applyCursorNow];
    });
}

// 仅观看时远端光标热点在当前显示器内的物理像素坐标。可在任意线程调用。
PWP_EXPORT void pwp_set_remote_cursor_position(void *handle, int visible, uint32_t x, uint32_t y,
                                               uint32_t source_width, uint32_t source_height)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return;
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        if (atomic_load(&p->cancelled)) return;
        [p->sessionView setRemoteCursorPositionVisible:visible != 0 x:x y:y
                                           sourceWidth:source_width sourceHeight:source_height];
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
    if (cb) {
        // 窗口在连接时就已经有焦点，不会再有通知，这里补发一次
        dispatch_async(dispatch_get_main_queue(), ^{
            if (p->window.isKeyWindow) {
                [p emitFocus:1];
            }
        });
    }
}

// 注册窗口焦点回调（在主线程、持 action_lock 调用）。传 NULL 注销，返回后不会再有回调。
PWP_EXPORT void pwp_set_focus_callback(void *handle, GgycFocusCallback cb, void *ctx)
{
    PwpPresenter *p = (__bridge PwpPresenter *)handle;
    if (!p) {
        return;
    }
    pthread_mutex_lock(&p->action_lock);
    p->focus_cb = cb;
    p->focus_ctx = ctx;
    pthread_mutex_unlock(&p->action_lock);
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
