import AVFoundation
import Synchronization

/// 48 kHz 双声道、每包 10 ms 的 Opus。和画面分开消费，跑在会话的音频队列上。
nonisolated final class OpusAudio: @unchecked Sendable {
    private let id: Int64
    private let failed: @MainActor @Sendable (String) -> Void
    private let active = Mutex(true)
    private let ring = AudioRing()
    private let engine = AVAudioEngine()
    private var observers: [any NSObjectProtocol] = []
    /// 引擎只在这个队列上启停，系统通知可能来自任何线程。
    private let control = DispatchQueue(label: "io.ggyc.audio-engine")

    init(id: Int64, failed: @escaping @MainActor @Sendable (String) -> Void) {
        self.id = id
        self.failed = failed
    }

    func stop() { active.withLock { $0 = false } }
    private var running: Bool { active.withLock { $0 } }

    func run() {
        let buffer = UnsafeMutablePointer<UInt8>.allocate(capacity: 4096)
        var meta = [Int64](repeating: 0, count: 6)
        var decoder: OpusDecoder?
        var next: UInt32?
        defer {
            buffer.deallocate()
            if decoder != nil { shutdown() }
        }
        while running {
            let size = Int(ggyc_read(id, true, buffer, 4096, &meta, 15))
            if size == -1 { return }
            guard size > 0, running else { continue }
            do {
                if decoder == nil {
                    decoder = try OpusDecoder()
                    // 对方真的有声音才占用声卡，不打断本机正在放的其他声音
                    try control.sync { try start() }
                }
                let seq = UInt32(truncatingIfNeeded: meta[1])
                if let expected = next {
                    let gap = Int32(bitPattern: seq &- expected)
                    if gap < 0 { continue }
                    if gap > 0 { decoder?.conceal(Int(min(gap, 5)), into: ring) }
                }
                next = seq &+ 1
                decoder?.decode(UnsafeRawBufferPointer(start: buffer, count: size), into: ring)
            } catch {
                let reason = error.localizedDescription
                DispatchQueue.main.async { [self] in
                    MainActor.assumeIsolated { if running { failed(reason) } }
                }
                return
            }
        }
    }

    private func start() throws {
        let session = AVAudioSession.sharedInstance()
        try session.setCategory(.playback, mode: .default)
        try? session.setPreferredSampleRate(Double(AudioRing.rate))
        try? session.setPreferredIOBufferDuration(0.005)
        try session.setActive(true)
        guard let format = AVAudioFormat(standardFormatWithSampleRate: Double(AudioRing.rate), channels: 2) else { return }
        let source = AVAudioSourceNode(format: format) { [ring] _, _, frames, list in
            let buffers = UnsafeMutableAudioBufferListPointer(list)
            guard buffers.count == 2,
                  let left = buffers[0].mData?.assumingMemoryBound(to: Float.self),
                  let right = buffers[1].mData?.assumingMemoryBound(to: Float.self) else { return noErr }
            ring.read(left, right, frames: Int(frames))
            return noErr
        }
        engine.attach(source)
        engine.connect(source, to: engine.mainMixerNode, format: format)
        try engine.start()
        let center = NotificationCenter.default
        // 插拔耳机等会让引擎停下来，来电等中断结束后也要自己恢复
        observers = [
            center.addObserver(forName: .AVAudioEngineConfigurationChange, object: engine, queue: nil) { [weak self] _ in
                self?.resume()
            },
            center.addObserver(forName: AVAudioSession.interruptionNotification, object: nil, queue: nil) { [weak self] note in
                let type = note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt
                if type == AVAudioSession.InterruptionType.ended.rawValue { self?.resume() }
            },
        ]
    }

    func resume() {
        control.async { [self] in
            guard running, !observers.isEmpty, !engine.isRunning else { return }
            try? AVAudioSession.sharedInstance().setActive(true)
            try? engine.start()
        }
    }

    private func shutdown() {
        control.sync {
            observers.forEach(NotificationCenter.default.removeObserver)
            observers = []
            engine.stop()
            try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        }
    }
}

/// 用系统自带的 Opus 解码器，一次一包。
nonisolated final class OpusDecoder {
    static let frames: AVAudioFrameCount = 480
    private let converter: AVAudioConverter
    private let packet: AVAudioCompressedBuffer
    private let pcm: AVAudioPCMBuffer

    init() throws {
        var description = AudioStreamBasicDescription(
            mSampleRate: Double(AudioRing.rate), mFormatID: kAudioFormatOpus, mFormatFlags: 0, mBytesPerPacket: 0,
            mFramesPerPacket: Self.frames, mBytesPerFrame: 0, mChannelsPerFrame: 2, mBitsPerChannel: 0, mReserved: 0)
        guard let input = AVAudioFormat(streamDescription: &description),
              let output = AVAudioFormat(standardFormatWithSampleRate: Double(AudioRing.rate), channels: 2),
              let converter = AVAudioConverter(from: input, to: output),
              let pcm = AVAudioPCMBuffer(pcmFormat: output, frameCapacity: 4 * Self.frames)
        else { throw BridgeError(message: "系统不支持 Opus 解码") }
        converter.primeMethod = .none
        self.converter = converter
        self.pcm = pcm
        packet = AVAudioCompressedBuffer(format: input, packetCapacity: 1, maximumPacketSize: 4096)
    }

    @discardableResult
    func decode(_ data: UnsafeRawBufferPointer, into ring: AudioRing) -> Int {
        guard let source = data.baseAddress, data.count <= 4096 else { return 0 }
        packet.data.copyMemory(from: source, byteCount: data.count)
        packet.byteLength = UInt32(data.count)
        packet.packetCount = 1
        packet.packetDescriptions?.pointee = AudioStreamPacketDescription(
            mStartOffset: 0, mVariableFramesInPacket: 0, mDataByteSize: UInt32(data.count))
        var fed = false
        pcm.frameLength = 0
        var error: NSError?
        converter.convert(to: pcm, error: &error) { [packet] _, status in
            status.pointee = fed ? .noDataNow : .haveData
            defer { fed = true }
            return fed ? nil : packet
        }
        push(into: ring)
        return Int(pcm.frameLength)
    }

    /// 没等到的包用上一段声音淡出代替，保持后面声音的时间不变。
    func conceal(_ packets: Int, into ring: AudioRing) {
        guard let channels = pcm.floatChannelData, pcm.frameLength > 0 else { return }
        for _ in 0..<packets {
            for channel in 0..<2 {
                for i in 0..<Int(pcm.frameLength) {
                    channels[channel][i] *= 0.6 * (1 - Float(i) / Float(pcm.frameLength))
                }
            }
            push(into: ring)
        }
    }

    private func push(into ring: AudioRing) {
        guard let channels = pcm.floatChannelData, pcm.frameLength > 0 else { return }
        ring.write(channels[0], channels[1], frames: Int(pcm.frameLength))
    }
}
