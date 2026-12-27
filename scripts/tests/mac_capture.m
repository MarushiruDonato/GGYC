// Exercise the real desktop frame scheduler and VideoToolbox without requesting
// screen access. The sample clock below substitutes for SCStream, not the encoder.
#import "GGMacCapture.m"
#include <assert.h>
#include <unistd.h>

typedef struct {
    unsigned frames, keys;
    double measureFrom;
    double start, last, maxGap;
    uint64_t captureUs, encodeUs;
} Result;

static int frame(void *context, const uint8_t *data, size_t length, int key, uint32_t captureUs,
                 uint32_t encodeUs, const char *error) {
    Result *r = context;
    if (error) fprintf(stderr, "%s\n", error);
    assert(!error && data && length && (key || r->keys));
    double now = CACurrentMediaTime();
    if (key) r->keys++;
    if (now < r->measureFrom) return 1;
    if (!r->frames) r->start = now;
    else r->maxGap = fmax(r->maxGap, now - r->last);
    r->last = now;
    r->frames++;
    r->captureUs += captureUs;
    r->encodeUs += encodeUs;
    return 1;
}

static CVPixelBufferRef surface(GGMacCapture *c, int bar) {
    CVPixelBufferRef image = NULL;
    CVPixelBufferPoolRef pool = VTCompressionSessionGetPixelBufferPool(c->encoder);
    assert(CVPixelBufferPoolCreatePixelBuffer(NULL, pool, &image) == kCVReturnSuccess);
    assert(CVPixelBufferLockBaseAddress(image, 0) == kCVReturnSuccess);
    size_t stride = CVPixelBufferGetBytesPerRowOfPlane(image, 0);
    uint8_t *plane = CVPixelBufferGetBaseAddressOfPlane(image, 0);
    for (size_t y = 0; y < c->params.height; y++) {
        memset(plane + y * stride, 20 + y * 150 / c->params.height, c->params.width);
        memset(plane + y * stride + 80 * bar, 230, 64);
    }
    memset(CVPixelBufferGetBaseAddressOfPlane(image, 1), 128,
           CVPixelBufferGetBytesPerRowOfPlane(image, 1) * c->params.height / 2);
    CVPixelBufferUnlockBaseAddress(image, 0);
    return image;
}

static void runVideo(int height, int sourceHz, int seconds, BOOL hevc, int quietSeconds) {
    GGMacCapture *c = [GGMacCapture new];
    Result result = {0};
    c->context = &result;
    c->handler = frame;
    c->params = (GGStreamParams){0, height * 16 / 9, height, 60, height == 2160 ? 48000 : 24000, 2, hevc, 0, 0, 0};
    BOOL onDemand = height == 1440 && sourceHz == 144;
    if (onDemand) {
        c->params.key_interval = 0;
        c->params.compact_refresh = 1;
    }
    c->queue = dispatch_queue_create("ggyc.test.frames", DISPATCH_QUEUE_SERIAL);
    c->gateQueue = dispatch_queue_create("ggyc.test.gate", DISPATCH_QUEUE_SERIAL);
    c->encodeQueue = dispatch_queue_create("ggyc.test.encoder", DISPATCH_QUEUE_SERIAL);
    assert(![c makeEncoder]);
    if (quietSeconds) {
        // Read back the hint on hardware that exposes it. Older encoders
        // may not support it and must still be able to start a stream.
        CFTypeRef value = NULL;
        OSStatus rc = VTSessionCopyProperty(c->encoder, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                                            NULL, &value);
        if (!rc && value) assert(CFEqual(value, kCFBooleanTrue));
        if (value) CFRelease(value);
    }
    [c prepareDesktopClock];
    CVPixelBufferRef images[5];
    for (int i = 0; i < 5; i++) images[i] = surface(c, i);
    CMVideoFormatDescriptionRef desc = NULL;
    assert(!CMVideoFormatDescriptionCreateForImageBuffer(NULL, images[0], &desc));
    id source = [NSObject new]; // The output callback takes a non-null sender.
    // A steady high-refresh source alone misses the 4K HEVC latency spike.
    // Feed sparse updates at 6 Hz first, then measure only the active phase.
    double begin = CACurrentMediaTime() + quietSeconds;
    result.measureFrom = begin;
    for (int i = -quietSeconds * 6; i < seconds * sourceHz; ++i) {
        @autoreleasepool {
            int hz = i < 0 ? 6 : sourceHz;
            double delay = begin + (double)i / hz - CACurrentMediaTime();
            if (delay > 0) usleep((useconds_t)(delay * 1000000));
            if (onDemand && i == 3 * sourceHz) {
                // The default encoder would have sent an unsolicited 120th-frame IDR.
                dispatch_sync(c->queue, ^{
                    Result *stats = c->context;
                    assert(stats->frames > 120 && stats->keys == 1);
                });
                assert(!gg_capture_bitrate((__bridge void *)c, 3200));
                gg_capture_keyframe((__bridge void *)c);
                dispatch_sync(c->queue, ^{
                    assert(c->params.kbps == 3200);
                });
            }
            CMSampleTimingInfo timing = {
                CMTimeMake(1, hz), CMTimeMakeWithSeconds(CACurrentMediaTime(), 1000000), kCMTimeInvalid
            };
            CMSampleBufferRef sample = NULL;
            int image = (i + quietSeconds * 6) % 5;
            assert(!CMSampleBufferCreateReadyWithImageBuffer(NULL, images[image], desc, &timing, &sample));
            NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, true);
            attachments.firstObject[SCStreamFrameInfoStatus] = @(SCFrameStatusComplete);
            dispatch_sync(c->queue, ^{
                [c stream:source didOutputSampleBuffer:sample ofType:SCStreamOutputTypeScreen];
            });
            CFRelease(sample);
        }
    }
    usleep(80000);
    [c stop];
    for (int i = 0; i < 5; i++) CVPixelBufferRelease(images[i]);
    CFRelease(desc);
    double fps = (result.frames - 1) / (result.last - result.start);
    printf("%s %dp60 input=%d Hz encoded=%.2f fps capture=%.2f ms encode=%.2f ms max gap=%.2f ms coalesced=%u busy=%u drops=%u keys=%u\n",
           hevc ? "HEVC" : "H.264", height, sourceHz, fps, result.captureUs / 1000.0 / result.frames,
           result.encodeUs / 1000.0 / result.frames, result.maxGap * 1000,
           c->coalesced, c->busy, c->vtDrops, result.keys);
    fflush(stdout);
    assert(result.frames > 1 && result.frames <= seconds * sourceHz);
    assert(fps < 62 && fps >= MIN(sourceHz, 60) * 0.85);
    if (onDemand) assert(result.keys == 2);
    if (seconds > 2 && !onDemand) assert(result.keys >= 2);
}

static void testDropRecovery(void) {
    GGMacCapture *c = [GGMacCapture new];
    c->inFlight = 2;
    [c finish:NULL status:noErr flags:kVTEncodeInfo_FrameDropped captured:0 submitted:0 requestedKey:NO];
    assert(!c->forceKey && c->vtDrops == 1);
    [c finish:NULL status:noErr flags:kVTEncodeInfo_FrameDropped captured:0 submitted:0 requestedKey:YES];
    assert(c->forceKey && c->vtDrops == 2);
}

// Force no explicit keyframes. Check the native encoder's safety interval even
// if WAN refreshes were disabled or delayed. The shell test decodes every AU.
static void testLongHEVC(const char *path) {
    const unsigned frames = 3700;
    GGMacCapture *c = [GGMacCapture new];
    c->params = (GGStreamParams){0, 1280, 720, 60, 6000, 0, 1, 1, 0, 0};
    c->queue = dispatch_queue_create("ggyc.test.long.frames", DISPATCH_QUEUE_SERIAL);
    c->gateQueue = dispatch_queue_create("ggyc.test.long.gate", DISPATCH_QUEUE_SERIAL);
    c->encodeQueue = dispatch_queue_create("ggyc.test.long.encoder", DISPATCH_QUEUE_SERIAL);
    assert(![c makeEncoder]);
    FILE *output = fopen(path, "wb");
    assert(output);
    CVPixelBufferRef images[6];
    for (int i = 0; i < 6; i++) images[i] = surface(c, i);
    __block unsigned count = 0, keys = 0, lastKey = 0;
    dispatch_semaphore_t slots = dispatch_semaphore_create(6);
    for (unsigned i = 0; i < frames; i++) {
        assert(!dispatch_semaphore_wait(slots, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC)));
        OSStatus rc = VTCompressionSessionEncodeFrameWithOutputHandler(
            c->encoder, images[i % 6], CMTimeMake(i, 60), CMTimeMake(1, 60), NULL, NULL,
            ^(OSStatus status, VTEncodeInfoFlags flags, CMSampleBufferRef sample) {
                @autoreleasepool {
                    assert(!status && sample && !(flags & kVTEncodeInfo_FrameDropped));
                    BOOL key = NO;
                    NSData *data = annexB(sample, YES, &key);
                    assert(data.length && fwrite(data.bytes, 1, data.length, output) == data.length);
                    if (key) {
                        assert(count - lastKey <= 1800);
                        lastKey = count;
                        keys++;
                    }
                    assert(keys && count - lastKey < 1800);
                    count++;
                }
                dispatch_semaphore_signal(slots);
            });
        assert(!rc);
    }
    assert(!VTCompressionSessionCompleteFrames(c->encoder, kCMTimeInvalid));
    for (int i = 0; i < 6; i++) CVPixelBufferRelease(images[i]);
    [c stop];
    assert(!fclose(output));
    assert(count == frames && keys >= 3);
    printf("HEVC long stream encoded=%u keys=%u\n", count, keys);
}

int main(int argc, const char **argv) {
    @autoreleasepool {
        assert(argc == 2);
        testDropRecovery();
        runVideo(2160, 60, 5, YES, 4);
        runVideo(2160, 144, 4, YES, 0);
        runVideo(2160, 72, 4, YES, 0);
        runVideo(1440, 144, 4, YES, 0);
        runVideo(1440, 144, 4, NO, 0);
        runVideo(1440, 30, 2, YES, 0);
        testLongHEVC(argv[1]);
    }
}
