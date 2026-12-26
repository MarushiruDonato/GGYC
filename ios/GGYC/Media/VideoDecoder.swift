import CoreMedia
import Synchronization
import VideoToolbox

/// 一轮画面输出对应一次串行的解码循环，跑在会话的视频队列上。参数变化只在下一个关键帧切换。
nonisolated final class VideoDecoder: @unchecked Sendable {
    enum Update: Sendable {
        case preparing
        case firstFrame(epoch: Int64, width: Int, height: Int, codec: String)
        case failed(String)
    }

    /// 本机能解的格式。模拟器报告没有硬件解码，但软件能解，照样上报以便联调。
    static let supported: [String] = {
        #if targetEnvironment(simulator)
        return ["h264", "hevc"]
        #else
        return VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) ? ["h264", "hevc"] : ["h264"]
        #endif
    }()

    private struct Progress {
        var active = true
        /// 送进去还没出来的帧数。
        var pending = 0
        /// 连续失败次数，出一帧就清零。
        var failures = 0
        var reported = false
    }

    private let id: Int64
    private let output: VideoOutput
    private let update: @MainActor @Sendable (Update) -> Void
    private let progress = Mutex(Progress())
    private var session: VTDecompressionSession?
    private var format: CMVideoFormatDescription?
    private var sets: [[UInt8]] = []
    private var hevc = false
    private var epoch: Int64 = -1

    init(id: Int64, output: VideoOutput, update: @escaping @MainActor @Sendable (Update) -> Void) {
        self.id = id
        self.output = output
        self.update = update
    }

    /// 可以在任何线程调用。解码循环最多再过几十毫秒退出。
    func stop() { progress.withLock { $0.active = false } }

    private var active: Bool { progress.withLock { $0.active } }

    private func post(_ value: Update) {
        DispatchQueue.main.async { [self] in
            MainActor.assumeIsolated { if active { update(value) } }
        }
    }

    func run() {
        var capacity = 2 << 20
        var buffer = UnsafeMutablePointer<UInt8>.allocate(capacity: capacity)
        var meta = [Int64](repeating: 0, count: 6)
        defer {
            reset()
            buffer.deallocate()
        }
        while active {
            let size = Int(ggyc_read(id, false, buffer, capacity, &meta, 35))
            if size == -1 { return }
            if size == -2 {
                guard capacity < 16 << 20 else { return post(.failed("视频帧超过解码缓冲区上限")) }
                capacity *= 2
                buffer.deallocate()
                buffer = .allocate(capacity: capacity)
                Bridge.action(id, "keyframe")
                continue
            }
            if size == 0 || !active { continue }
            // 每帧的临时对象当场释放，不等队列空闲
            let problem = autoreleasepool { decode(UnsafeRawBufferPointer(start: buffer, count: size), meta) }
            if let problem { return post(.failed(problem)) }
        }
    }

    /// 返回不为空表示没法继续。
    private func decode(_ data: UnsafeRawBufferPointer, _ meta: [Int64]) -> String? {
        let isHevc = meta[0] == 1
        let unit = AccessUnit(data, hevc: isHevc)
        if meta[3] != 0 {
            let found = unit.parameterSets()
            let changed = found.map { $0 != sets } ?? false
            if session == nil || isHevc != hevc || meta[4] != epoch || changed {
                guard Bridge.action(id, "preparing", ["epoch": meta[4]]) else { return nil }
                reset()
                post(.preparing)
                if let found { sets = found } else if isHevc != hevc { sets = [] }
                hevc = isHevc
                epoch = meta[4]
                if let problem = open() { return problem }
            }
        }
        guard let session, let format, meta[4] == epoch, isHevc == hevc else {
            Bridge.action(id, "keyframe")
            return nil
        }
        guard let sample = unit.sample(format: format) else { return nil }
        let pending = progress.withLock { $0.pending += 1; return $0.pending }
        if pending > 48 { return "解码器没有返回画面" }

        // 回调在解码器自己的线程上，只用这里取好的值
        let (frame, capture, current, codec) = (meta[1], meta[2], epoch, isHevc ? "HEVC" : "H.264")
        let size = CMVideoFormatDescriptionGetPresentationDimensions(
            format, usePixelAspectRatio: false, useCleanAperture: true)
        let start = DispatchTime.now().uptimeNanoseconds
        let status = VTDecompressionSessionDecodeFrame(
            session, sampleBuffer: sample, flags: [._EnableAsynchronousDecompression], infoFlagsOut: nil
        ) { [self] status, _, image, _, _ in
            guard status == noErr, let image else {
                return finish(status)
            }
            let elapsed = (DispatchTime.now().uptimeNanoseconds - start) / 1000
            ggyc_decoded(id, frame, capture, Int64(elapsed))
            guard active, output.show(image) else { return finish(noErr) }
            let first = progress.withLock { state in
                state.pending -= 1
                state.failures = 0
                defer { state.reported = true }
                return !state.reported
            }
            if first {
                post(.firstFrame(epoch: current, width: Int(size.width), height: Int(size.height), codec: codec))
            }
        }
        if status != noErr {
            // 同步报错时不会再有回调。应用切到后台后系统会收走解码器，回来重建即可
            finish(status)
            reset()
            Bridge.action(id, "keyframe")
        }
        let failures = progress.withLock { $0.failures }
        return failures > 5 ? "解码器连续出错（\(status)），请尝试 H.264 或较低分辨率。" : nil
    }

    private func finish(_ status: OSStatus) {
        progress.withLock {
            $0.pending -= 1
            if status != noErr { $0.failures += 1 }
        }
        if status != noErr { Bridge.action(id, "keyframe") }
    }

    private func open() -> String? {
        guard let format = AccessUnit.format(sets, hevc: hevc) else { return "无法识别视频参数" }
        let attributes: [CFString: Any] = [
            kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            kCVPixelBufferIOSurfacePropertiesKey: [CFString: Any](),
        ]
        var created: VTDecompressionSession?
        let status = VTDecompressionSessionCreate(
            allocator: nil, formatDescription: format, decoderSpecification: nil,
            imageBufferAttributes: attributes as CFDictionary, outputCallback: nil, decompressionSessionOut: &created)
        guard status == noErr, let created else {
            return "无法解码 \(hevc ? "HEVC" : "H.264")（\(status)）。请尝试 H.264 或较低分辨率。"
        }
        VTSessionSetProperty(created, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        session = created
        self.format = format
        return nil
    }

    private func reset() {
        if let session {
            VTDecompressionSessionWaitForAsynchronousFrames(session)
            VTDecompressionSessionInvalidate(session)
        }
        session = nil
        format = nil
        progress.withLock {
            $0.pending = 0
            $0.reported = false
        }
    }
}
