#pragma once
#import <Foundation/Foundation.h>
#import <CoreMedia/CoreMedia.h>
#import "GGMacCapture.h"

// Owned by one SCStream, used only from its serial output queue.
@interface GGMacAudio : NSObject
- (instancetype)initWithHandler:(GGAudioHandler)handler context:(void *)context
                      diagnostic:(GGDiagnosticHandler)diagnostic;
- (void)consume:(CMSampleBufferRef)sample generation:(uint64_t)generation;
@end
