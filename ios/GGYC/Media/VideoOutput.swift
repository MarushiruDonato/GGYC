import AVFoundation

/// 解码后的画面交给系统的样本缓冲图层显示。画中画也从这个图层取画面，所以由会话一直持有它。
nonisolated final class VideoOutput: @unchecked Sendable {
    let layer = AVSampleBufferDisplayLayer()
    private let renderer: AVSampleBufferVideoRenderer
    private var format: CMVideoFormatDescription?

    @MainActor init() {
        renderer = layer.sampleBufferRenderer
        // 图层的大小已经按画面比例算好，见 Viewport
        layer.videoGravity = .resize
        layer.backgroundColor = CGColor(gray: 0, alpha: 1)
        // 常亮由会话按设置管理
        layer.preventsDisplaySleepDuringVideoPlayback = false
    }

    /// 只在解码回调里按顺序调用。返回是否已交给图层。
    func show(_ image: CVImageBuffer) -> Bool {
        if format.map({ !CMVideoFormatDescriptionMatchesImageBuffer($0, imageBuffer: image) }) ?? true {
            format = nil
            CMVideoFormatDescriptionCreateForImageBuffer(allocator: nil, imageBuffer: image, formatDescriptionOut: &format)
        }
        guard let format else { return false }
        var timing = CMSampleTimingInfo(
            duration: .invalid, presentationTimeStamp: CMClockGetTime(CMClockGetHostTimeClock()), decodeTimeStamp: .invalid)
        var sample: CMSampleBuffer?
        CMSampleBufferCreateReadyWithImageBuffer(
            allocator: nil, imageBuffer: image, formatDescription: format, sampleTiming: &timing, sampleBufferOut: &sample)
        guard let sample else { return false }
        // 不按时间戳排队，来一帧显示一帧
        if let list = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true) as? [NSMutableDictionary] {
            list.first?[kCMSampleAttachmentKey_DisplayImmediately] = true
        }
        if renderer.status == .failed || renderer.requiresFlushToResumeDecoding { renderer.flush() }
        renderer.enqueue(sample)
        return renderer.status != .failed
    }

    func clear() {
        renderer.flush(removingDisplayedImage: true, completionHandler: nil)
    }
}
