#import <Cocoa/Cocoa.h>

// 与 media-mac/src/macos_impl/session.rs 的操作队列同步。
typedef NS_ENUM(int32_t, GGAction) {
    GGProfile = 1, GGMonitor, GGQuit, GGControl, GGAudio, GGFollow, GGCodec,
    GGLatency, GGOffset, GGLimit, GGEncoder, GGStats, GGCenter, GGFixedProfile,
    GGFileTransfer,
    GGSetHeight, GGSetFps, GGSetQuality, GGAutoRes,
    GGSimQueue, GGSimPreset, GGSimDelay, GGSimLoss
};
typedef struct { int32_t kind, arg1, arg2, arg3; } GgycMenuAction;

@protocol GGSessionDelegate <NSObject>
- (void)pushMenuAction:(GgycMenuAction)action;
- (void)pushEvent:(int)event;
- (void)setControl:(BOOL)on;
- (void)releaseAllInput;
- (void)sendShortcut:(NSArray<NSNumber *> *)keys;
- (void)toggleFS;
@end

@interface GGSessionView : NSView
@property(nonatomic, weak) id<GGSessionDelegate> delegate;
@property(nonatomic, readonly) BOOL streaming;
@property(nonatomic) BOOL control;
@property(nonatomic) NSSize videoSize;
- (instancetype)initWithVideo:(NSView *)video name:(NSString *)name;
- (void)apply:(NSDictionary *)update;
- (void)showQualityAt:(NSPoint)point;
- (BOOL)overControls:(NSPoint)point;
- (void)togglePin;
- (void)cycleMonitor;
- (void)selectMonitorSlot:(int)slot;
- (void)setRemoteCursor:(NSBitmapImageRep *)rep hotX:(int)hotX hotY:(int)hotY sourceWidth:(int)srcW;
- (void)setRemoteCursorVisible:(BOOL)visible;
- (void)setRemoteCursorPositionVisible:(BOOL)visible x:(uint32_t)x y:(uint32_t)y
                           sourceWidth:(uint32_t)sw sourceHeight:(uint32_t)sh;
- (void)invalidate;
@end
