// A real CMSampleBuffer -> GGMacAudio -> Opus decode test. No audio devices or desktop access.
#import "GGMacAudio.h"
#import <opus.h>
#import <assert.h>
#import <math.h>

typedef struct {
    OpusDecoder *decoder;
    FILE *synthetic;
    int packets;
    uint64_t generation;
    // Energy at each input frequency in each decoded channel.
    double re[2][2], im[2][2];
} Output;

static uint64_t receive(void *ctx, uint64_t generation, const uint8_t *bytes, size_t len) {
    Output *out = ctx;
    assert(bytes && generation == out->generation);
    assert(len == 160 && opus_packet_get_nb_samples(bytes, (int)len, 48000) == 480);
    if (out->synthetic && out->packets < 100) assert(fwrite(bytes, 1, len, out->synthetic) == len);
    float samples[960];
    assert(opus_decode_float(out->decoder, bytes, (int)len, samples, 480, 0) == 480);
    for (int i = 0; i < 480; ++i) {
        for (int tone = 0; tone < 2; ++tone) {
            double phase = (out->packets * 480 + i) * 2 * M_PI * (tone ? 880 : 440) / 48000;
            for (int c = 0; c < 2; ++c) {
                out->re[c][tone] += samples[2 * i + c] * cos(phase);
                out->im[c][tone] += samples[2 * i + c] * sin(phase);
            }
        }
    }
    out->packets++;
    return generation;
}

static CMSampleBufferRef sample(int start, int count, BOOL planar, int rate) {
    float left[1024], right[1024], interleaved[2048];
    assert(count > 0 && count <= 1024);
    for (int i = 0; i < count; ++i) {
        double t = (i + start) * 2 * M_PI / rate;
        interleaved[2 * i] = left[i] = 0.4 * sin(440 * t);
        interleaved[2 * i + 1] = right[i] = 0.4 * sin(880 * t);
    }
    UInt32 frameBytes = (planar ? 1 : 2) * sizeof(float);
    AudioStreamBasicDescription fmt = {
        .mSampleRate = rate, .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked |
                        (planar ? kAudioFormatFlagIsNonInterleaved : 0),
        .mFramesPerPacket = 1, .mBytesPerPacket = frameBytes, .mBytesPerFrame = frameBytes,
        .mBitsPerChannel = 32, .mChannelsPerFrame = 2
    };
    CMAudioFormatDescriptionRef desc = NULL;
    assert(CMAudioFormatDescriptionCreate(NULL, &fmt, 0, NULL, 0, NULL, NULL, &desc) == 0);
    CMSampleBufferRef buffer = NULL;
    CMSampleTimingInfo time = { CMTimeMake(1, rate), CMTimeMake(start, rate), kCMTimeInvalid };
    size_t size = frameBytes;
    assert(CMSampleBufferCreate(NULL, NULL, false, NULL, NULL, desc, count, 1,
                                 &time, 1, &size, &buffer) == 0);
    CFRelease(desc);
    struct { AudioBufferList list; AudioBuffer extra; } storage = {0};
    storage.list.mNumberBuffers = planar ? 2 : 1;
    storage.list.mBuffers[0] = (AudioBuffer){planar ? 1 : 2, count * frameBytes, planar ? left : interleaved};
    storage.extra = (AudioBuffer){1, count * frameBytes, right};
    assert(CMSampleBufferSetDataBufferFromAudioBufferList(buffer, NULL, NULL, 0, &storage.list) == 0);
    assert(CMSampleBufferSetDataReady(buffer) == 0);
    return buffer;
}

static void exercise(BOOL planar, FILE *synthetic) {
    Output out = {.synthetic = synthetic, .generation = 1};
    out.decoder = opus_decoder_create(48000, 2, NULL);
    assert(out.decoder);
    GGMacAudio *audio = [[GGMacAudio alloc] initWithHandler:receive context:&out diagnostic:NULL];
    assert(audio);
    int frames = 0;
    while (frames < 48000) {
        int count = MIN(512, 48000 - frames);
        CMSampleBufferRef block = sample(frames, count, planar, 48000);
        [audio consume:block generation:out.generation];
        CFRelease(block);
        frames += count;
        assert(out.packets == frames / 480);
    }
    assert(out.packets == 100);
    for (int c = 0; c < 2; ++c) {
        double tone = hypot(out.re[c][c], out.im[c][c]);
        double other = hypot(out.re[c][1-c], out.im[c][1-c]);
        assert(tone > 3000 && tone > 10 * other);
    }
    // A half packet before muting must not be completed with post-resume samples.
    for (int i = 0; i < 3; ++i) {
        if (i == 1) out.generation++;
        CMSampleBufferRef block = sample(frames, 240, planar, 48000);
        [audio consume:block generation:out.generation];
        CFRelease(block);
        frames += 240;
        assert(out.packets == 100 + (i == 2));
    }
    CMSampleBufferRef bad = sample(0, 960, planar, 44100);
    [audio consume:bad generation:out.generation];
    CFRelease(bad);
    assert(out.packets == 101);
    opus_decoder_destroy(out.decoder);
    printf("PASS %s stereo PCM: 440/880 Hz, 100 Opus packets/s, 160 B/packet, clean resume\n",
           planar ? "planar" : "interleaved");
}

int main(int argc, char **argv) {
    @autoreleasepool {
        FILE *synthetic = argc > 1 ? fopen(argv[1], "wb") : NULL;
        assert(argc == 1 || synthetic);
        exercise(YES, synthetic);
        if (synthetic) assert(!fclose(synthetic));
        exercise(NO, NULL);
    }
}
