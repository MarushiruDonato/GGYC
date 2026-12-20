#import "GGMacCapture.h"
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>
#import <CoreGraphics/CoreGraphics.h>
#import <QuartzCore/QuartzCore.h>

size_t gg_displays(GGDisplay *out, size_t capacity) {
    CGDirectDisplayID ids[32];
    uint32_t count = 0;
    if (CGGetActiveDisplayList(32, ids, &count) != kCGErrorSuccess) return 0;
    // Stable order. The first monitor is always the main display.
    for (uint32_t i = 0; i < count; i++) {
        if (ids[i] == CGMainDisplayID()) {
            ids[i] = ids[0];
            ids[0] = CGMainDisplayID();
            break;
        }
    }
    count = MIN(count, capacity);
    for (uint32_t i = 0; i < count; i++) {
        CGRect bounds = CGDisplayBounds(ids[i]);
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(ids[i]);
        size_t width = mode ? CGDisplayModeGetPixelWidth(mode) : CGDisplayPixelsWide(ids[i]);
        size_t height = mode ? CGDisplayModeGetPixelHeight(mode) : CGDisplayPixelsHigh(ids[i]);
        if (mode) CGDisplayModeRelease(mode);
        out[i] = (GGDisplay){ ids[i], (uint32_t)width, (uint32_t)height,
                              (int32_t)bounds.origin.x, (int32_t)bounds.origin.y,
                              (int32_t)bounds.size.width, (int32_t)bounds.size.height };
    }
    return count;
}

int gg_screen_access(int request) {
    return CGPreflightScreenCaptureAccess() || (request && CGRequestScreenCaptureAccess());
}

int gg_desktop_active(void) {
    @autoreleasepool {
        NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
        return [session[(__bridge NSString *)kCGSessionOnConsoleKey] boolValue]
            && [session[(__bridge NSString *)kCGSessionLoginDoneKey] boolValue]
            && ![session[@"CGSSessionScreenIsLocked"] boolValue];
    }
}

static uint32_t micros(double seconds) {
    return (uint32_t)fmin(fmax(seconds * 1e6, 0), UINT32_MAX);
}

static CMVideoCodecType codecType(BOOL hevc) {
    return hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264;
}

int gg_hardware_encoder(int hevc) {
    @autoreleasepool {
        CFArrayRef encoders = NULL;
        if (VTCopyVideoEncoderList(NULL, &encoders) != noErr || !encoders) return 0;
        for (NSDictionary *entry in CFBridgingRelease(encoders)) {
            if ([entry[(__bridge NSString *)kVTVideoEncoderList_CodecType] unsignedIntValue] == codecType(hevc)
                && [entry[(__bridge NSString *)kVTVideoEncoderList_IsHardwareAccelerated] boolValue]) return 1;
        }
        return 0;
    }
}

// VideoToolbox supplies length-prefixed NALs. Both remote decoders expect an
// Annex B access unit, including the current VPS/SPS/PPS on every random access.
static NSData *annexB(CMSampleBufferRef sample, BOOL hevc, BOOL *key) {
    CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
    if (!format || !block) return nil;
    NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
    *key = ![attachments.firstObject[(__bridge NSString *)kCMSampleAttachmentKey_NotSync] boolValue];
    const uint8_t prefix[] = { 0, 0, 0, 1 };
    size_t total = CMBlockBufferGetDataLength(block), sets = 0;
    NSMutableData *data = [NSMutableData dataWithCapacity:total + 128];
    int field = 0;
    for (size_t i = 0; i == 0 || (*key && i < sets); i++) {
        const uint8_t *bytes = NULL;
        size_t length = 0;
        OSStatus err = hevc
            ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(format, i, &bytes, &length, &sets, &field)
            : CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, i, &bytes, &length, &sets, &field);
        if (err || !bytes || !length || field < 1 || field > 4) return nil;
        if (*key) {
            [data appendBytes:prefix length:4];
            [data appendBytes:bytes length:length];
        }
    }
    if (!total) return nil;
    for (size_t offset = 0; offset < total;) {
        uint8_t sizeBytes[4] = {0};
        if (total - offset < (size_t)field ||
            CMBlockBufferCopyDataBytes(block, offset, field, sizeBytes) != noErr) return nil;
        offset += field;
        uint32_t length = 0;
        for (int j = 0; j < field; j++) length = (length << 8) | sizeBytes[j];
        if (length == 0 || length > total - offset) return nil;
        [data appendBytes:prefix length:4];
        size_t start = data.length;
        [data increaseLengthBy:length];
        if (CMBlockBufferCopyDataBytes(block, offset, length, (uint8_t *)data.mutableBytes + start) != noErr)
            return nil;
        offset += length;
    }
    return data;
}

@interface GGMacCapture : NSObject <SCStreamDelegate, SCStreamOutput> {
@public
    dispatch_queue_t queue, encodeQueue;
    GGStreamParams params;
    GGFrameHandler handler;
    void *context;
    VTCompressionSessionRef encoder;
    SCStream *stream;
    id activity;
    dispatch_source_t timer;
    CVPixelBufferRef latest;
    uint64_t frameNumber;
    double latestTime, lastSubmitted, lastAccessCheck, lastKey;
    int inFlight;
    BOOL forceKey, closed, failed, pending, lowLatency;
}
- (NSString *)start;
- (void)stop;
- (OSStatus)bitrate:(uint32_t)kbps;
- (void)submit:(CVPixelBufferRef)image captured:(double)captured;
@end

@implementation GGMacCapture

- (void)fail:(NSString *)error {
    if (closed || failed) return;
    failed = YES;
    handler(context, NULL, 0, 0, 0, 0, error.UTF8String);
}

- (OSStatus)bitrate:(uint32_t)kbps {
    OSStatus status = VTSessionSetProperty(encoder, kVTCompressionPropertyKey_AverageBitRate,
                                           (__bridge CFTypeRef)@(kbps * 1000ULL));
    // Short burst allowance for large IDRs. The transport still paces packets.
    if (!status) {
        NSArray *limit = @[ @(kbps * 1000ULL * 3 / 16), @1 ];
        VTSessionSetProperty(encoder, kVTCompressionPropertyKey_DataRateLimits, (__bridge CFArrayRef)limit);
    }
    return status;
}

- (NSString *)makeEncoder {
    NSDictionary *spec = @{
        (__bridge NSString *)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: @YES
    };
    NSDictionary *attrs = @{
        (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
        (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{}
    };
    // 4K H.264 can otherwise buffer several frames. Other profiles are faster
    // on the normal real-time path, especially HEVC on Apple Silicon.
    lowLatency = !params.hevc && params.height >= 2160 && params.fps >= 60;
    if (lowLatency) {
        NSMutableDictionary *fast = [spec mutableCopy];
        fast[(__bridge NSString *)kVTVideoEncoderSpecification_EnableLowLatencyRateControl] = @YES;
        OSStatus status = VTCompressionSessionCreate(NULL, params.width, params.height, codecType(params.hevc),
                (__bridge CFDictionaryRef)fast, (__bridge CFDictionaryRef)attrs, NULL, NULL, NULL, &encoder);
        if (status != noErr) lowLatency = NO;
    }
    OSStatus status = noErr;
    if (!lowLatency) {
        status = VTCompressionSessionCreate(NULL, params.width, params.height, codecType(params.hevc),
                (__bridge CFDictionaryRef)spec, (__bridge CFDictionaryRef)attrs, NULL, NULL, NULL, &encoder);
    }
    if (status != noErr) return [NSString stringWithFormat:@"VideoToolbox 创建硬件编码器失败 (%d)", status];
    VTSessionSetProperty(encoder, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    VTSessionSetProperty(encoder, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    VTSessionSetProperty(encoder, kVTCompressionPropertyKey_ProfileLevel,
                        params.hevc ? kVTProfileLevel_HEVC_Main_AutoLevel : kVTProfileLevel_H264_High_AutoLevel);
    VTSessionSetProperty(encoder, kVTCompressionPropertyKey_ExpectedFrameRate, (__bridge CFTypeRef)@(params.fps));
    VTSessionSetProperty(encoder, kVTCompressionPropertyKey_MaxFrameDelayCount, (__bridge CFTypeRef)@1);
    if (params.key_interval) {
        VTSessionSetProperty(encoder, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                             (__bridge CFTypeRef)@(params.key_interval));
    }
    status = [self bitrate:params.kbps];
    if (!status) status = VTCompressionSessionPrepareToEncodeFrames(encoder);
    if (status) return [NSString stringWithFormat:@"VideoToolbox 启动编码失败 (%d)", status];
    forceKey = YES;
    return nil;
}

- (void)finish:(CMSampleBufferRef)sample status:(OSStatus)result flags:(VTEncodeInfoFlags)flags
       captured:(uint32_t)captureUs submitted:(double)sent {
    --inFlight;
    if (closed || failed) return;
    if (result) {
        [self fail:[NSString stringWithFormat:@"VideoToolbox 编码失败 (%d)", result]];
        return;
    }
    if (sample && !(flags & kVTEncodeInfo_FrameDropped)) {
        BOOL key = NO;
        NSData *data = annexB(sample, params.hevc, &key);
        if (!data) {
            [self fail:@"VideoToolbox 输出格式无效"];
            return;
        }
        if (!handler(context, data.bytes, data.length, key, captureUs,
                     micros(CACurrentMediaTime() - sent), NULL)) forceKey = YES;
    } else {
        forceKey = YES;
    }
    if (pending && latest) [self submit:latest captured:latestTime];
}

// State and callbacks live on queue. Some hardware modes block inside
// EncodeFrame. Keep that call off the SCStream queue and replace waiting
// frames with the most recent surface instead of accumulating latency.
- (void)submit:(CVPixelBufferRef)image captured:(double)captured {
    if (closed || failed) return;
    if (inFlight >= (lowLatency ? 1 : 2)) {
        pending = YES;
        latestTime = captured;
        return;
    }
    pending = NO;
    lastSubmitted = CACurrentMediaTime();
    if (params.key_interval && lastSubmitted - lastKey >= params.key_interval) forceKey = YES;
    if (forceKey) lastKey = lastSubmitted;
    NSDictionary *options = forceKey ? @{(__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES} : nil;
    forceKey = NO;
    ++inFlight;
    CVPixelBufferRetain(image);
    dispatch_async(encodeQueue, ^{
        @autoreleasepool {
            double sent = CACurrentMediaTime();
            uint32_t captureUs = micros(sent - captured);
            CMTime pts = CMTimeMakeWithSeconds(sent, 1000000);
            OSStatus status = VTCompressionSessionEncodeFrameWithOutputHandler(self->encoder, image, pts,
                CMTimeMake(1, self->params.fps), (__bridge CFDictionaryRef)options, NULL,
                ^(OSStatus result, VTEncodeInfoFlags flags, CMSampleBufferRef sample) {
                    if (sample) CFRetain(sample);
                    dispatch_async(self->queue, ^{
                        @autoreleasepool {
                            [self finish:sample status:result flags:flags captured:captureUs submitted:sent];
                            if (sample) CFRelease(sample);
                        }
                    });
                });
            CVPixelBufferRelease(image);
            if (status) {
                dispatch_async(self->queue, ^{
                    --self->inFlight;
                    [self fail:[NSString stringWithFormat:@"无法提交硬件编码帧 (%d)", status]];
                });
            }
        }
    });
}

- (void)stream:(SCStream *)sender didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    @autoreleasepool {
        if (closed || failed || type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sample)) return;
        NSArray *info = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
        NSNumber *state = info.firstObject[SCStreamFrameInfoStatus];
        if (!state) return;
        switch (state.integerValue) {
            case SCFrameStatusIdle: return;
            case SCFrameStatusBlank:
            case SCFrameStatusSuspended:
            case SCFrameStatusStopped:
                [self fail:@"屏幕已关闭或共享已停止"];
                return;
            case SCFrameStatusComplete: break;
            default:
                // Wait for a fresh complete surface after a stream change.
                pending = NO;
                if (latest) { CVPixelBufferRelease(latest); latest = NULL; }
                forceKey = YES;
                return;
        }
        CVPixelBufferRef image = CMSampleBufferGetImageBuffer(sample);
        if (!image) return;
        if (latest) CVPixelBufferRelease(latest);
        latest = CVPixelBufferRetain(image);
        double captured = CMTimeGetSeconds(CMSampleBufferGetPresentationTimeStamp(sample));
        double now = CACurrentMediaTime();
        if (!isfinite(captured) || fabs(now - captured) > 2.0) captured = now;
        [self submit:image captured:captured];
    }
}

- (void)stream:(SCStream *)sender didStopWithError:(NSError *)error {
    dispatch_async(queue, ^{
        [self fail:error.localizedDescription ?: @"屏幕采集已停止"];
    });
}

// Exercise the real encoder, wire format and decoder without desktop access.
- (void)pattern {
    CVPixelBufferRef image = NULL;
    CVPixelBufferPoolRef pool = VTCompressionSessionGetPixelBufferPool(encoder);
    if (!pool || CVPixelBufferPoolCreatePixelBuffer(NULL, pool, &image) != kCVReturnSuccess) {
        [self fail:@"无法分配测试画面"];
        return;
    }
    if (CVPixelBufferLockBaseAddress(image, 0) != kCVReturnSuccess) {
        CVPixelBufferRelease(image);
        [self fail:@"无法写入测试画面"];
        return;
    }
    size_t w = params.width, h = params.height;
    size_t stride = CVPixelBufferGetBytesPerRowOfPlane(image, 0);
    uint8_t *y = CVPixelBufferGetBaseAddressOfPlane(image, 0);
    // A moving bar makes missed frames visible. Changing tiles in the centre
    // exercise packetization and rate control even when the desktop is idle.
    size_t x = frameNumber++ * 12 % (w - 64);
    uint32_t seed = (uint32_t)frameNumber | 0x80000000u;
    for (size_t i = 0; i < h; i++) {
        uint8_t *line = y + i * stride;
        memset(line, 32 + i * 160 / h, w);
        if (i >= h / 4 && i < h * 3 / 4) {
            if ((i - h / 4) % 4 == 0) {
                for (size_t j = w / 4; j < w * 3 / 4; j += 4) {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    memset(line + j, 24 + (seed % 208), 4);
                }
            } else {
                memcpy(line + w / 4, line - stride + w / 4, w / 2);
            }
        }
        memset(line + x, 225, 64);
    }
    size_t uvStride = CVPixelBufferGetBytesPerRowOfPlane(image, 1);
    uint8_t *uv = CVPixelBufferGetBaseAddressOfPlane(image, 1);
    for (size_t j = 0; j < w; j += 2) {
        uv[j] = 64 + j * 128 / w;
        uv[j + 1] = 192 - j * 128 / w;
    }
    for (size_t i = 1; i < h / 2; i++) memcpy(uv + i * uvStride, uv, w);
    CVPixelBufferUnlockBaseAddress(image, 0);
    if (latest) CVPixelBufferRelease(latest);
    latest = image;
    [self submit:image captured:CACurrentMediaTime()];
}

- (NSString *)start {
    if (!params.test && !gg_desktop_active()) return @"请解锁 Mac 后再共享屏幕";
    if (!params.test && !gg_screen_access(0)) return @"请在系统设置中允许 GG远程 录制屏幕";
    NSString *error = [self makeEncoder];
    if (error) return error;
    if (!params.test) {
        dispatch_semaphore_t wait = dispatch_semaphore_create(0);
        __block SCShareableContent *content;
        __block NSError *failure;
        [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:YES
            completionHandler:^(SCShareableContent *list, NSError *err) {
                content = list;
                failure = err;
                dispatch_semaphore_signal(wait);
            }];
        if (dispatch_semaphore_wait(wait, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)))
            return @"获取显示器列表超时";
        if (!content) return failure.localizedDescription ?: @"无法读取可共享显示器";
        SCDisplay *display = nil;
        for (SCDisplay *candidate in content.displays) {
            if (candidate.displayID == params.display) { display = candidate; break; }
        }
        if (!display || display.width <= 0 || display.height <= 0) return @"所选显示器已断开";
        SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
        SCStreamConfiguration *cfg = [SCStreamConfiguration new];
        cfg.width = params.width;
        cfg.height = params.height;
        cfg.minimumFrameInterval = CMTimeMake(1, params.fps);
        cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        cfg.colorMatrix = kCGDisplayStreamYCbCrMatrix_ITU_R_709_2;
        cfg.queueDepth = 5;
        cfg.showsCursor = YES;
        cfg.scalesToFit = YES;
        cfg.backgroundColor = CGColorGetConstantColor(kCGColorBlack);
        if (@available(macOS 14.0, *)) cfg.preservesAspectRatio = YES;
        double scale = fmin((double)params.width / display.width, (double)params.height / display.height);
        double w = round(display.width * scale / 2) * 2;
        double h = round(display.height * scale / 2) * 2;
        cfg.destinationRect = CGRectMake((params.width-w)/2, (params.height-h)/2, w, h);
        cfg.capturesAudio = NO;
        stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:self];
        NSError *addError = nil;
        if (![stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:queue error:&addError])
            return addError.localizedDescription ?: @"无法添加屏幕采集输出";
        [stream startCaptureWithCompletionHandler:^(NSError *err) {
            failure = err;
            dispatch_semaphore_signal(wait);
        }];
        if (dispatch_semaphore_wait(wait, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)))
            return @"启动屏幕采集超时";
        if (failure) return failure.localizedDescription;
        if (params.keep_awake) {
            activity = [[NSProcessInfo processInfo]
                beginActivityWithOptions:NSActivityUserInitiated | NSActivityIdleDisplaySleepDisabled
                                  reason:@"GG远程正在共享屏幕"];
        }
    }
    // ScreenCaptureKit is event driven. Refresh an unchanged desktop periodically
    // so keyframe requests and the host's stall detector still work.
    timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, queue);
    uint64_t interval = params.test ? NSEC_PER_SEC / params.fps : 50 * NSEC_PER_MSEC;
    dispatch_source_set_timer(timer, DISPATCH_TIME_NOW, interval, NSEC_PER_MSEC);
    __weak GGMacCapture *weakSelf = self;
    dispatch_source_set_event_handler(timer, ^{
        @autoreleasepool {
            GGMacCapture *capture = weakSelf;
            if (!capture || capture->closed || capture->failed) return;
            if (!capture->params.test && CACurrentMediaTime() - capture->lastAccessCheck >= 0.5) {
                capture->lastAccessCheck = CACurrentMediaTime();
                if (!gg_desktop_active() || !gg_screen_access(0)) {
                    [capture fail:@"桌面已锁定或录屏权限已撤销"];
                    return;
                }
            }
            if (capture->params.test) {
                [capture pattern];
            } else if (capture->latest && (capture->forceKey || CACurrentMediaTime() - capture->lastSubmitted >= 0.25)) {
                [capture submit:capture->latest captured:CACurrentMediaTime()];
            }
        }
    });
    dispatch_resume(timer);
    return nil;
}

- (void)stop {
    dispatch_sync(queue, ^{
        self->closed = YES;
        if (self->timer) {
            dispatch_source_cancel(self->timer);
            self->timer = nil;
        }
        if (self->latest) { CVPixelBufferRelease(self->latest); self->latest = NULL; }
    });
    // No new submissions after closed. Drain existing submissions before
    // invalidation. Late callbacks only observe closed on the first queue.
    dispatch_sync(encodeQueue, ^{
        if (self->encoder) {
            VTCompressionSessionInvalidate(self->encoder);
            CFRelease(self->encoder);
            self->encoder = NULL;
        }
    });
    if (activity) {
        [[NSProcessInfo processInfo] endActivity:activity];
        activity = nil;
    }
    if (stream) {
        SCStream *old = stream;
        stream = nil;
        [old removeStreamOutput:self type:SCStreamOutputTypeScreen error:nil];
        dispatch_semaphore_t stopped = dispatch_semaphore_create(0);
        [old stopCaptureWithCompletionHandler:^(NSError *error) { (void)error; dispatch_semaphore_signal(stopped); }];
        dispatch_semaphore_wait(stopped, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
    }
}
@end

void *gg_capture_create(const GGStreamParams *params, GGFrameHandler handler, void *context,
                        char *error, size_t errorSize) {
    @autoreleasepool {
        GGMacCapture *capture = [GGMacCapture new];
        capture->queue = dispatch_queue_create("ggyc.capture", dispatch_queue_attr_make_with_qos_class(
                                             DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
        capture->encodeQueue = dispatch_queue_create("ggyc.encode", dispatch_queue_attr_make_with_qos_class(
                                             DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
        capture->params = *params;
        capture->handler = handler;
        capture->context = context;
        NSString *failure = [capture start];
        if (failure) {
            snprintf(error, errorSize, "%s", failure.UTF8String);
            [capture stop];
            return NULL;
        }
        return (__bridge_retained void *)capture;
    }
}

int gg_capture_bitrate(void *handle, uint32_t kbps) {
    @autoreleasepool {
        GGMacCapture *capture = (__bridge GGMacCapture *)handle;
        __block OSStatus status;
        dispatch_sync(capture->encodeQueue, ^{
            status = [capture bitrate:kbps];
        });
        return status;
    }
}

void gg_capture_keyframe(void *handle) {
    GGMacCapture *capture = (__bridge GGMacCapture *)handle;
    dispatch_async(capture->queue, ^{ capture->forceKey = YES; });
}

void gg_capture_stop(void *handle) {
    @autoreleasepool {
        GGMacCapture *capture = CFBridgingRelease(handle);
        [capture stop];
    }
}
