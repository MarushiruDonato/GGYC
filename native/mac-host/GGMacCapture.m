#import "GGMacCapture.h"
#import "GGMacAudio.h"
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>
#import <CoreGraphics/CoreGraphics.h>
#import <QuartzCore/QuartzCore.h>
#import <IOKit/pwr_mgt/IOPMLib.h>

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

static BOOL onConsole(NSDictionary *session) {
    return [session[(__bridge NSString *)kCGSessionOnConsoleKey] boolValue]
        && [session[(__bridge NSString *)kCGSessionLoginDoneKey] boolValue];
}

// The lock screen belongs to the logged-in user's own session, so it can be captured and
// unlocked from here. The login window after logout and other users' sessions cannot.
int gg_session_active(void) {
    @autoreleasepool {
        return onConsole(CFBridgingRelease(CGSessionCopyCurrentDictionary()));
    }
}

int gg_desktop_active(void) {
    @autoreleasepool {
        NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
        return onConsole(session) && ![session[@"CGSSessionScreenIsLocked"] boolValue];
    }
}

void gg_wake_display(void) {
    // The assertion expires by itself, following the user's display sleep setting.
    IOPMAssertionID assertion = kIOPMNullAssertionID;
    IOPMAssertionDeclareUserActivity(CFSTR("GG remote session"), kIOPMUserActiveLocal, &assertion);
}

// A sleeping display delivers no frames, and a monitor can take seconds to come back.
static void waitForDisplay(CGDirectDisplayID display) {
    if (!CGDisplayIsAsleep(display)) return;
    gg_wake_display();
    for (int i = 0; i < 60 && CGDisplayIsAsleep(display); i++) usleep(50 * 1000);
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
    // gateQueue only waits for the network gate, so encodeQueue is never held up by it.
    dispatch_queue_t queue, gateQueue, encodeQueue;
    GGStreamParams params;
    GGFrameHandler handler;
    GGAudioHandler audioHandler;
    GGDiagnosticHandler diagnostic;
    GGGateWait gateWait;
    GGMacAudio *audio;
    SCStreamConfiguration *configuration;
    BOOL configUpdating, audioEnabled, appliedCursor, wantedCursor;
    uint64_t audioGeneration, wantedAudio;
    double nextAudioCheck, nextConfigCheck;
    void *context;
    VTCompressionSessionRef encoder;
    SCStream *stream;
    id activity;
    dispatch_source_t timer, videoDeadline;
    CVPixelBufferRef latest;
    uint64_t frameNumber;
    // Number of encoder rebuilds. Written on encodeQueue while queue waits, read on both.
    uint32_t encoderEpoch;
    // Submissions are numbered on queue. The rest describes the last encoded frame, on encodeQueue.
    uint64_t submitted, encodedOrder, encodedKeyOrder;
    uint32_t encodedEpoch;
    double latestTime, lastSubmitted, lastAccessCheck, lastKey;
    double nextVideoTime, statsSince;
    uint32_t fresh, idle, coalesced, busy, refreshes, encoded, vtDrops, keyframes;
    size_t largestKey;
    uint64_t totalCaptureUs, totalEncodeUs;
    int inFlight;
    BOOL forceKey, closed, failed, pending, lowLatency, deadlineArmed;
}
- (NSString *)start;
- (void)stop;
- (OSStatus)bitrate:(uint32_t)kbps;
- (void)submit:(CVPixelBufferRef)image captured:(double)captured;
- (void)drainDesktop;
- (void)requestKeyframe;
@end

@implementation GGMacCapture

- (void)fail:(NSString *)error {
    if (closed || failed) return;
    failed = YES;
    handler(context, NULL, 0, 0, 0, 0, error.UTF8String);
}

// SetAudio and cursor visibility share the same SCStream configuration update path.
// Never start a second screen capture.
- (void)syncConfiguration {
    if (closed || failed || configUpdating || !stream || !configuration) return;
    double now = CACurrentMediaTime();
    if (now < nextConfigCheck) return;
    BOOL wantAudio = audio && wantedAudio != 0;
    BOOL needAudio = audio && (audioEnabled != wantAudio);
    BOOL needCursor = appliedCursor != wantedCursor;
    if (!needAudio && !needCursor) {
        if (audio) audioGeneration = wantedAudio;
        return;
    }
    if (needAudio) audioGeneration = 0;
    configUpdating = YES;
    uint64_t targetAudioGen = wantedAudio;
    BOOL targetCursor = wantedCursor;
    if (audio) configuration.capturesAudio = wantAudio;
    configuration.showsCursor = targetCursor;
    [stream updateConfiguration:configuration completionHandler:^(NSError *error) {
        dispatch_async(self->queue, ^{
            if (self->closed || self->failed) return;
            self->configUpdating = NO;
            if (error) {
                self->nextConfigCheck = CACurrentMediaTime() + (needAudio ? 2.0 : 0.5);
                if (self->diagnostic) self->diagnostic([NSString stringWithFormat:
                    @"mac-host: ScreenCaptureKit configuration failed (%ld)", (long)error.code].UTF8String);
                return;
            }
            self->appliedCursor = targetCursor;
            if (needAudio) {
                self->audioEnabled = targetAudioGen != 0;
                self->audioGeneration = targetAudioGen;
                if (self->diagnostic) self->diagnostic(targetAudioGen ?
                    "audio: system output enabled, excluding GGYC" : "audio: system output muted");
            } else if (self->audio) {
                self->audioGeneration = self->wantedAudio;
            }
            [self syncConfiguration];
        });
    }];
}

- (void)updateAudio:(double)now {
    if (!audio || now < nextAudioCheck) return;
    nextAudioCheck = now + 0.04;
    wantedAudio = audioHandler(context, 0, NULL, 0);
    [self syncConfiguration];
}

- (void)report:(double)now {
    double seconds = now - statsSince;
    if (!diagnostic || seconds < 3.0) return;
    diagnostic([NSString stringWithFormat:
        @"target_fps=%u source_fps=%.1f idle=%u coalesced=%u encoder_busy=%u refresh=%u "
         "encoded_fps=%.1f vt_drops=%u capture_ms=%.2f encode_ms=%.2f audio=%d keys=%u max_key_bytes=%zu",
        params.fps, fresh / seconds, idle, coalesced, busy, refreshes, encoded / seconds, vtDrops,
        totalCaptureUs / (1000.0 * MAX(1u, encoded)), totalEncodeUs / (1000.0 * MAX(1u, encoded)),
        audioEnabled, keyframes, largestKey].UTF8String);
    statsSince = now;
    fresh = idle = coalesced = busy = refreshes = encoded = vtDrops = 0;
    keyframes = 0;
    largestKey = 0;
    totalCaptureUs = totalEncodeUs = 0;
}

- (OSStatus)bitrate:(uint32_t)kbps {
    OSStatus status = VTSessionSetProperty(encoder, kVTCompressionPropertyKey_AverageBitRate,
                                           (__bridge CFTypeRef)@(kbps * 1000ULL));
    // Short burst allowance for large IDRs. The transport still paces packets.
    if (!status) {
        params.kbps = kbps;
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
    // At 1440p60 and above, H.264 can otherwise queue several frames and
    // miss capture deadlines. HEVC keeps normal rate control and its GOP limit.
    lowLatency = !params.hevc && params.height >= 1440 && params.fps >= 60;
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
    // RealTime only promises to keep up with the frame rate: with a quiet desktop the encoder drops to a
    // lower clock and every frame takes twice as long (M4, 4K HEVC at 7 fps: 22.6 ms instead of 10.5).
    // Without it each frame is finished as fast as possible, at the same bitrate and quality.
    // The low-latency rate control already runs at full speed.
    VTSessionSetProperty(encoder, kVTCompressionPropertyKey_RealTime, lowLatency ? kCFBooleanTrue : kCFBooleanFalse);
    VTSessionSetProperty(encoder, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    VTSessionSetProperty(encoder, kVTCompressionPropertyKey_ProfileLevel,
                        params.hevc ? kVTProfileLevel_HEVC_Main_AutoLevel : kVTProfileLevel_H264_High_AutoLevel);
    VTSessionSetProperty(encoder, kVTCompressionPropertyKey_ExpectedFrameRate, (__bridge CFTypeRef)@(params.fps));
    if (@available(macOS 15.0, *)) {
        VTSessionSetProperty(encoder, kVTCompressionPropertyKey_MaximumRealTimeFrameRate,
                             (__bridge CFTypeRef)@(params.fps));
    }
    VTSessionSetProperty(encoder, kVTCompressionPropertyKey_MaxFrameDelayCount, (__bridge CFTypeRef)@1);
    // On M4 the default 4K HEVC encoder can take ~60 ms per frame when
    // a quiet desktop resumes at 60 Hz. Apply this optional hint on every
    // session creation, including compact refreshes after a bitrate cut.
    if (params.hevc && params.height >= 2160 && params.fps >= 60) {
        OSStatus speed = VTSessionSetProperty(encoder, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                                              kCFBooleanTrue);
        if (diagnostic) {
            diagnostic([NSString stringWithFormat:@"VideoToolbox: hevc_speed_priority=%d status=%d",
                        speed == noErr, speed].UTF8String);
        }
    }
    // Leaving this unset inserts a large IDR every 120 frames. On Apple HEVC
    // the 11-bit picture order count wraps after 2048 pictures. Long test
    // streams lose their reference chain there, so refresh before the wrap.
    // H.264 and explicit recovery requests do not need this HEVC safeguard.
    OSStatus gop = VTSessionSetProperty(encoder, kVTCompressionPropertyKey_MaxKeyFrameInterval,
                                       (__bridge CFTypeRef)@(params.hevc ? 1800 : 1000000));
    if (gop && diagnostic) diagnostic("VideoToolbox: long GOP unavailable, using encoder default");
    // submit: owns the explicit time interval. A second VT duration timer
    // can expire one source frame earlier and cause two adjacent IDRs.
    status = [self bitrate:params.kbps];
    if (!status) status = VTCompressionSessionPrepareToEncodeFrames(encoder);
    if (status) return [NSString stringWithFormat:@"VideoToolbox 启动编码失败 (%d)", status];
    forceKey = YES;
    return nil;
}

// A forced IDR can still use the old rate-control history after a large
// bitrate cut. A fresh encoder starts at the new budget. Use it for WAN
// recovery and scheduled HEVC refreshes, never for ordinary frame drops.
// Both queues are serialized here. Completion handlers post back asynchronously.
- (void)requestKeyframe {
    if (closed || failed || forceKey) return;
    forceKey = YES;
    if (!params.compact_refresh || !lastSubmitted) return;
    dispatch_sync(encodeQueue, ^{
        VTCompressionSessionRef previous = self->encoder;
        if (self->inFlight && VTCompressionSessionCompleteFrames(previous, kCMTimeInvalid)) return;
        BOOL oldMode = self->lowLatency;
        self->encoder = NULL;
        NSString *error = [self makeEncoder];
        if (error) {
            // Keep the capture, audio and working encoder alive. The normal
            // ForceKeyFrame request will still run on the next submission.
            if (self->encoder) {
                VTCompressionSessionInvalidate(self->encoder);
                CFRelease(self->encoder);
            }
            self->encoder = previous;
            self->lowLatency = oldMode;
            if (self->diagnostic) self->diagnostic("compact refresh unavailable, using regular IDR");
            return;
        }
        self->encoderEpoch++;
        VTCompressionSessionInvalidate(previous);
        CFRelease(previous);
    });
}

- (void)finish:(CMSampleBufferRef)sample status:(OSStatus)result flags:(VTEncodeInfoFlags)flags
       captured:(uint32_t)captureUs submitted:(double)sent requestedKey:(BOOL)requestedKey {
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
        uint32_t encodeUs = micros(CACurrentMediaTime() - sent);
        encoded++;
        if (key) {
            keyframes++;
            largestKey = MAX(largestKey, data.length);
        }
        totalCaptureUs += captureUs;
        totalEncodeUs += encodeUs;
        if (!handler(context, data.bytes, data.length, key, captureUs, encodeUs, NULL)) forceKey = YES;
    } else {
        vtDrops++;
        // A frame dropped inside VT never entered the reference chain. Turning
        // each rate-control drop into an IDR can starve all subsequent frames.
        // A requested refresh still has to reach the receiver.
        if (requestedKey) forceKey = YES;
    }
    [self submitPending];
}

- (void)submitPending {
    if (!pending || !latest) return;
    if (params.test) [self submit:latest captured:latestTime];
    else [self drainDesktop];
}

// A display at 144 Hz does not divide evenly into 60 Hz. Keep only the newest
// real surface until each deadline. A late frame never incurs a catch-up burst.
- (void)drainDesktop {
    if (closed || failed || !pending || !latest) return;
    double now = CACurrentMediaTime();
    double remaining = nextVideoTime - now;
    if (remaining > 0.00025 && !forceKey) {
        if (!deadlineArmed) {
            deadlineArmed = YES;
            dispatch_source_set_timer(videoDeadline,
                dispatch_time(DISPATCH_TIME_NOW, (int64_t)(remaining * NSEC_PER_SEC)),
                DISPATCH_TIME_FOREVER, 150 * NSEC_PER_USEC);
        }
        return;
    }
    if (inFlight >= (lowLatency ? 1 : 2)) {
        busy++;
        return;
    }
    double interval = 1.0 / params.fps;
    // Allow a late surface to keep its place in the display cadence, but
    // never follow it with a catch-up frame less than half an interval later.
    nextVideoTime = (remaining < -interval || forceKey ? now : MAX(nextVideoTime, now - interval * 0.5)) + interval;
    [self submit:latest captured:latestTime];
}

// State and callbacks live on queue. Some hardware modes block inside
// EncodeFrame. Keep that call off the SCStream queue and replace waiting
// frames with the most recent surface instead of accumulating latency.
- (void)submit:(CVPixelBufferRef)image captured:(double)captured {
    [self submit:image captured:captured gated:YES];
}

- (void)submit:(CVPixelBufferRef)image captured:(double)captured gated:(BOOL)gated {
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
    BOOL requestedKey = forceKey;
    NSDictionary *options = requestedKey ? @{(__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES} : nil;
    forceKey = NO;
    ++inFlight;
    CVPixelBufferRetain(image);
    uint32_t epoch = encoderEpoch;
    uint64_t order = ++submitted;
    if (!gated) {
        [self encode:image captured:captured options:options requestedKey:requestedKey epoch:epoch order:order];
        return;
    }
    dispatch_async(gateQueue, ^{
        if (self->gateWait) self->gateWait(self->context);
        [self encode:image captured:captured options:options requestedKey:requestedKey epoch:epoch order:order];
    });
}

- (void)encode:(CVPixelBufferRef)image captured:(double)captured options:(NSDictionary *)options
  requestedKey:(BOOL)requestedKey epoch:(uint32_t)epoch order:(uint64_t)order {
    dispatch_async(encodeQueue, ^{
        @autoreleasepool {
            // A frame that waited at the gate while the encoder was rebuilt is stale. Encoding it
            // would add an extra IDR right before the requested one, so send the newest instead.
            // This slot has already waited: the replacement must not queue at the gate again, or
            // repeated requests on a congested link would hold back every frame until the session
            // is considered stalled.
            // The replacement overtakes a frame still waiting at the gate. That one is stale too:
            // its picture is older, and the keyframe it asked for has usually been sent already.
            BOOL stale = epoch != self->encoderEpoch || order < self->encodedOrder;
            // After a rebuild the next frame is a keyframe anyway.
            BOOL keyLost = requestedKey && epoch == self->encoderEpoch && order > self->encodedKeyOrder;
            if (stale || self->closed || self->failed) {
                CVPixelBufferRelease(image);
                dispatch_async(self->queue, ^{
                    --self->inFlight;
                    if (stale && keyLost) self->forceKey = YES;
                    if (stale && self->latest) {
                        [self submit:self->latest captured:MAX(captured, self->latestTime) gated:NO];
                    }
                });
                return;
            }
            // The first frame of a new encoder is always a keyframe.
            if (requestedKey || epoch != self->encodedEpoch) self->encodedKeyOrder = order;
            self->encodedOrder = order;
            self->encodedEpoch = epoch;
            double sent = CACurrentMediaTime();
            uint32_t captureUs = micros(sent - captured);
            CMTime pts = CMTimeMakeWithSeconds(sent, 1000000);
            OSStatus status = VTCompressionSessionEncodeFrameWithOutputHandler(self->encoder, image, pts,
                CMTimeMake(1, self->params.fps), (__bridge CFDictionaryRef)options, NULL,
                ^(OSStatus result, VTEncodeInfoFlags flags, CMSampleBufferRef sample) {
                    if (sample) CFRetain(sample);
                    dispatch_async(self->queue, ^{
                        @autoreleasepool {
                            [self finish:sample status:result flags:flags captured:captureUs submitted:sent
                             requestedKey:requestedKey];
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
        if (closed || failed || !CMSampleBufferIsValid(sample)) return;
        if (type == SCStreamOutputTypeAudio) {
            if (audioGeneration) [audio consume:sample generation:audioGeneration];
            return;
        }
        if (type != SCStreamOutputTypeScreen) return;
        NSArray *info = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
        NSNumber *state = info.firstObject[SCStreamFrameInfoStatus];
        if (!state) return;
        switch (state.integerValue) {
            case SCFrameStatusIdle: idle++; return;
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
        fresh++;
        if (pending) coalesced++;
        latestTime = captured;
        pending = YES;
        [self drainDesktop];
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

// While locked, the display must stay on long enough to type the password:
// once it sleeps the capture stops and the session ends.
- (void)updateAwake {
    BOOL hold = params.keep_awake || !gg_desktop_active();
    if (hold == (activity != nil)) return;
    if (hold) {
        activity = [[NSProcessInfo processInfo]
            beginActivityWithOptions:NSActivityUserInitiated | NSActivityIdleDisplaySleepDisabled
                              reason:@"GG远程正在共享屏幕"];
    } else {
        [[NSProcessInfo processInfo] endActivity:activity];
        activity = nil;
    }
}

- (void)prepareDesktopClock {
    __weak GGMacCapture *weakSelf = self;
    videoDeadline = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, queue);
    dispatch_source_set_event_handler(videoDeadline, ^{
        @autoreleasepool {
            GGMacCapture *capture = weakSelf;
            if (!capture || capture->closed) return;
            capture->deadlineArmed = NO;
            [capture drainDesktop];
        }
    });
    dispatch_resume(videoDeadline);
}

- (NSString *)start {
    if (!params.test && !gg_session_active()) return @"请先登录这台 Mac 再共享屏幕";
    if (!params.test && !gg_screen_access(0)) return @"请在系统设置中允许 GG远程 录制屏幕";
    NSString *error = [self makeEncoder];
    if (error) return error;
    __weak GGMacCapture *weakSelf = self;
    statsSince = CACurrentMediaTime();
    if (!params.test) {
        waitForDisplay(params.display);
        [self prepareDesktopClock];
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
        // ScreenCaptureKit rounds non-integral intervals to display ticks.
        // On a 144 Hz desktop even a 120 Hz limit can miss entire updates.
        // At interactive rates sample the actual compositor clock, then pace
        // only complete surfaces. Keep the capture budget for low-fps modes.
        cfg.minimumFrameInterval = params.fps >= 60 ? kCMTimeZero : CMTimeMake(1, params.fps * 2);
        cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        cfg.colorMatrix = kCGDisplayStreamYCbCrMatrix_ITU_R_709_2;
        cfg.queueDepth = 5;
        appliedCursor = params.cursor_embedded != 0;
        wantedCursor = appliedCursor;
        cfg.showsCursor = appliedCursor;
        cfg.scalesToFit = YES;
        cfg.backgroundColor = CGColorGetConstantColor(kCGColorBlack);
        if (@available(macOS 14.0, *)) cfg.preservesAspectRatio = YES;
        double scale = fmin((double)params.width / display.width, (double)params.height / display.height);
        double w = round(display.width * scale / 2) * 2;
        double h = round(display.height * scale / 2) * 2;
        cfg.destinationRect = CGRectMake((params.width-w)/2, (params.height-h)/2, w, h);
        cfg.capturesAudio = NO;
        if (audioHandler) {
            cfg.sampleRate = 48000;
            cfg.channelCount = 2;
            cfg.excludesCurrentProcessAudio = !params.relay_playback;
        }
        configuration = cfg;
        stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:self];
        NSError *addError = nil;
        if (![stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:queue error:&addError])
            return addError.localizedDescription ?: @"无法添加屏幕采集输出";
        if (audioHandler) {
            audio = [[GGMacAudio alloc] initWithHandler:audioHandler context:context diagnostic:diagnostic];
            if (!audio || ![stream addStreamOutput:self type:SCStreamOutputTypeAudio
                                 sampleHandlerQueue:queue error:&addError]) {
                if (diagnostic) diagnostic("audio: cannot attach system audio, continuing with video");
                audio = nil;
            }
        }
        [stream startCaptureWithCompletionHandler:^(NSError *err) {
            failure = err;
            dispatch_semaphore_signal(wait);
        }];
        if (dispatch_semaphore_wait(wait, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)))
            return @"启动屏幕采集超时";
        if (failure) return failure.localizedDescription;
        [self updateAwake];
    }
    // ScreenCaptureKit is event driven. Refresh an unchanged desktop periodically
    // so keyframe requests and the host's stall detector still work.
    timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, queue);
    uint64_t interval = params.test ? NSEC_PER_SEC / params.fps : 50 * NSEC_PER_MSEC;
    dispatch_source_set_timer(timer, DISPATCH_TIME_NOW, interval, NSEC_PER_MSEC);
    dispatch_source_set_event_handler(timer, ^{
        @autoreleasepool {
            GGMacCapture *capture = weakSelf;
            if (!capture || capture->closed || capture->failed) return;
            double now = CACurrentMediaTime();
            if (!capture->params.test && now - capture->lastAccessCheck >= 0.5) {
                capture->lastAccessCheck = now;
                if (!gg_session_active() || !gg_screen_access(0)) {
                    [capture fail:@"已退出登录、切换用户或录屏权限已撤销"];
                    return;
                }
                [capture updateAwake];
            }
            if (capture->params.test) {
                [capture pattern];
            } else {
                [capture updateAudio:now];
                [capture syncConfiguration];
                [capture report:now];
                if (capture->latest && !capture->pending &&
                    (capture->forceKey || now - capture->lastSubmitted >= 0.25)) {
                    capture->refreshes++;
                    capture->latestTime = now;
                    capture->pending = YES;
                    [capture drainDesktop];
                }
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
        if (self->videoDeadline) {
            dispatch_source_cancel(self->videoDeadline);
            self->videoDeadline = nil;
        }
        if (self->latest) { CVPixelBufferRelease(self->latest); self->latest = NULL; }
    });
    // The caller has already opened the gate. Frames leaving it still go to encodeQueue.
    dispatch_sync(gateQueue, ^{});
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
        if (audio) [old removeStreamOutput:self type:SCStreamOutputTypeAudio error:nil];
        dispatch_semaphore_t stopped = dispatch_semaphore_create(0);
        [old stopCaptureWithCompletionHandler:^(NSError *error) { (void)error; dispatch_semaphore_signal(stopped); }];
        dispatch_semaphore_wait(stopped, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
    }
}
@end

void *gg_capture_create(const GGStreamParams *params, GGFrameHandler handler, GGAudioHandler audio,
                        GGDiagnosticHandler diagnostic, GGGateWait gateWait, void *context,
                        char *error, size_t errorSize) {
    @autoreleasepool {
        GGMacCapture *capture = [GGMacCapture new];
        capture->queue = dispatch_queue_create("ggyc.capture", dispatch_queue_attr_make_with_qos_class(
                                             DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
        capture->gateQueue = dispatch_queue_create("ggyc.gate", dispatch_queue_attr_make_with_qos_class(
                                             DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
        capture->encodeQueue = dispatch_queue_create("ggyc.encode", dispatch_queue_attr_make_with_qos_class(
                                             DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
        capture->params = *params;
        capture->handler = handler;
        capture->audioHandler = params->test ? NULL : audio;
        capture->diagnostic = diagnostic;
        capture->gateWait = gateWait;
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
    dispatch_async(capture->queue, ^{ [capture requestKeyframe]; });
}

void gg_capture_set_cursor_embedded(void *handle, int embedded) {
    GGMacCapture *capture = (__bridge GGMacCapture *)handle;
    dispatch_async(capture->queue, ^{
        capture->wantedCursor = embedded != 0;
        capture->nextConfigCheck = 0;
        [capture syncConfiguration];
    });
}

void gg_capture_stop(void *handle) {
    @autoreleasepool {
        GGMacCapture *capture = CFBridgingRelease(handle);
        [capture stop];
    }
}
