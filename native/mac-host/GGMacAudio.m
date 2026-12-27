#import "GGMacAudio.h"
#import <opus.h>
#import <math.h>

enum { SampleRate = 48000, Channels = 2, FrameSize = 480, PacketCapacity = 400 };

@implementation GGMacAudio {
    OpusEncoder *encoder;
    GGAudioHandler output;
    GGDiagnosticHandler logMessage;
    void *context;
    float pcm[FrameSize * Channels];
    size_t filled;
    uint64_t subscription;
    double nextPTS;
    BOOL warned, sent;
}

- (instancetype)initWithHandler:(GGAudioHandler)handler context:(void *)ctx
                      diagnostic:(GGDiagnosticHandler)diagnostic {
    if (!(self = [super init])) return nil;
    int status = 0;
    encoder = opus_encoder_create(SampleRate, Channels, OPUS_APPLICATION_RESTRICTED_LOWDELAY, &status);
    if (!encoder || status != OPUS_OK ||
        opus_encoder_ctl(encoder, OPUS_SET_BITRATE(128000)) != OPUS_OK ||
        opus_encoder_ctl(encoder, OPUS_SET_VBR(0)) != OPUS_OK ||
        // 丢包后马上恢复，理由见 media-win/src/audio.rs 的 AUDIO_EXPECTED_LOSS
        opus_encoder_ctl(encoder, OPUS_SET_PACKET_LOSS_PERC(10)) != OPUS_OK) return nil;
    output = handler;
    logMessage = diagnostic;
    context = ctx;
    return self;
}

- (void)dealloc {
    if (encoder) opus_encoder_destroy(encoder);
}

// ScreenCaptureKit normally returns two non-interleaved Float32 planes. Accept
// packed stereo and mono as well. A callback need not align with a 10 ms packet.
- (void)consume:(CMSampleBufferRef)sample generation:(uint64_t)generation {
    if (!generation || !CMSampleBufferDataIsReady(sample)) return;
    CMAudioFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
    const AudioStreamBasicDescription *desc = format ? CMAudioFormatDescriptionGetStreamBasicDescription(format) : NULL;
    CMItemCount count = CMSampleBufferGetNumSamples(sample);
    if (count <= 0) return;
    if (!desc || desc->mFormatID != kAudioFormatLinearPCM || desc->mSampleRate != SampleRate ||
        !(desc->mFormatFlags & kAudioFormatFlagIsFloat) ||
        (desc->mFormatFlags & kAudioFormatFlagIsBigEndian) || desc->mBitsPerChannel != 32 ||
        (desc->mChannelsPerFrame != 1 && desc->mChannelsPerFrame != 2)) {
        if (!warned && logMessage) logMessage("audio: unsupported ScreenCaptureKit PCM format");
        warned = YES;
        return;
    }
    UInt32 channels = desc->mChannelsPerFrame;
    BOOL planar = (desc->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    UInt32 planes = planar ? channels : 1;
    // CoreMedia can return kCMSampleBufferError_ArrayTooSmall for a *larger*
    // list on packed stereo. Describe exactly the number of planes in the ASBD.
    struct { AudioBufferList list; AudioBuffer extra; } storage = {0};
    size_t listSize = offsetof(AudioBufferList, mBuffers) + planes * sizeof(AudioBuffer);
    CMBlockBufferRef block = NULL;
    OSStatus err = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sample, NULL, &storage.list, listSize, NULL, NULL,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, &block);
    if (err != noErr || !block) {
        if (block) CFRelease(block);
        if (!warned && logMessage) logMessage("audio: cannot read ScreenCaptureKit buffers");
        warned = YES;
        return;
    }
    const AudioBuffer *buffers = storage.list.mBuffers;
    UInt32 stride = planar ? 1 : channels;
    BOOL valid = storage.list.mNumberBuffers == planes &&
                 desc->mBytesPerFrame == stride * sizeof(float);
    for (UInt32 i = 0; valid && i < storage.list.mNumberBuffers; i++) {
        valid = buffers[i].mData && buffers[i].mNumberChannels == stride &&
                (size_t)count <= buffers[i].mDataByteSize / desc->mBytesPerFrame;
    }
    if (!valid) {
        CFRelease(block);
        if (!warned && logMessage) logMessage("audio: invalid PCM layout");
        warned = YES;
        return;
    }
    double pts = CMTimeGetSeconds(CMSampleBufferGetPresentationTimeStamp(sample));
    if (generation != subscription || (isfinite(pts) && fabs(pts - nextPTS) > 0.02)) {
        // Never complete a packet with samples from before mute or a device change.
        filled = 0;
        opus_encoder_ctl(encoder, OPUS_RESET_STATE);
        subscription = generation;
    }
    nextPTS = pts + (double)count / SampleRate;
    const float *left = buffers[0].mData;
    const float *right = channels == 1 ? left : planar ? buffers[1].mData : left + 1;
    for (CMItemCount i = 0; i < count; ++i) {
        pcm[2 * filled] = left[i * stride];
        pcm[2 * filled + 1] = right[i * stride];
        if (++filled == FrameSize) {
            unsigned char packet[PacketCapacity];
            int n = opus_encode_float(encoder, pcm, FrameSize, packet, sizeof(packet));
            filled = 0;
            if (n <= 0) {
                if (!warned && logMessage) logMessage("audio: Opus encoding failed");
                warned = YES;
                continue;
            }
            if (output(context, generation, packet, (size_t)n) != generation) break;
            if (!sent && logMessage) logMessage("audio: first Opus packet, 48000 Hz stereo 10 ms");
            sent = YES;
        }
    }
    CFRelease(block);
}
@end
