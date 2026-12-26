import CoreMedia

/// 主机发来的是带起始码的访问单元。VideoToolbox 要的是带长度前缀的 NAL 和单独的参数集。
nonisolated struct AccessUnit {
    /// 每个 NAL 在原数据里的范围，不含起始码。
    private(set) var units: [Range<Int>] = []
    private let data: UnsafeRawBufferPointer
    private let hevc: Bool

    init(_ data: UnsafeRawBufferPointer, hevc: Bool) {
        self.data = data
        self.hevc = hevc
        var start: Int?
        var i = 0
        let end = data.count
        func close(_ stop: Int) {
            guard let start else { return }
            // 四字节起始码多出来的 0 和结尾填充的 0 都不属于 NAL
            var stop = stop
            while stop > start, data[stop - 1] == 0 { stop -= 1 }
            if stop > start { units.append(start..<stop) }
        }
        while i + 2 < end {
            if data[i + 2] > 1 {
                i += 3
            } else if data[i] == 0, data[i + 1] == 0, data[i + 2] == 1 {
                close(i)
                start = i + 3
                i += 3
            } else {
                i += 1
            }
        }
        close(end)
    }

    private func kind(_ unit: Range<Int>) -> UInt8 {
        hevc ? (data[unit.lowerBound] >> 1) & 63 : data[unit.lowerBound] & 31
    }

    /// 按 VPS、SPS、PPS（H.264 没有 VPS）的顺序返回参数集，缺一个都不算。
    func parameterSets() -> [[UInt8]]? {
        let wanted: [UInt8] = hevc ? [32, 33, 34] : [7, 8]
        let sets = wanted.compactMap { type in
            units.first { kind($0) == type }.map { [UInt8](data[$0]) }
        }
        return sets.count == wanted.count ? sets : nil
    }

    static func format(_ sets: [[UInt8]], hevc: Bool) -> CMVideoFormatDescription? {
        var format: CMFormatDescription?
        let flat = sets.flatMap { $0 }
        let status = flat.withUnsafeBufferPointer { bytes -> OSStatus in
            guard let base = bytes.baseAddress else { return -1 }
            var offset = 0
            let pointers = sets.map { set in
                defer { offset += set.count }
                return base + offset
            }
            let sizes = sets.map(\.count)
            return hevc
                ? CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    allocator: nil, parameterSetCount: sets.count, parameterSetPointers: pointers,
                    parameterSetSizes: sizes, nalUnitHeaderLength: 4, extensions: nil, formatDescriptionOut: &format)
                : CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    allocator: nil, parameterSetCount: sets.count, parameterSetPointers: pointers,
                    parameterSetSizes: sizes, nalUnitHeaderLength: 4, formatDescriptionOut: &format)
        }
        return status == noErr ? format : nil
    }

    /// 去掉参数集和分隔符，其余 NAL 换成 4 字节长度前缀，装进可以送解码的样本。
    func sample(format: CMVideoFormatDescription) -> CMSampleBuffer? {
        let skipped: Set<UInt8> = hevc ? [32, 33, 34, 35] : [7, 8, 9]
        let kept = units.filter { !skipped.contains(kind($0)) }
        var size = kept.reduce(0) { $0 + 4 + $1.count }
        guard size > 0, let source = data.baseAddress else { return nil }
        var block: CMBlockBuffer?
        guard CMBlockBufferCreateWithMemoryBlock(
            allocator: nil, memoryBlock: nil, blockLength: size, blockAllocator: nil, customBlockSource: nil,
            offsetToData: 0, dataLength: size, flags: kCMBlockBufferAssureMemoryNowFlag, blockBufferOut: &block) == noErr,
            let block else { return nil }
        var target: UnsafeMutablePointer<CChar>?
        guard CMBlockBufferGetDataPointer(
            block, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: nil, dataPointerOut: &target) == noErr,
            var out = target.map(UnsafeMutableRawPointer.init) else { return nil }
        for unit in kept {
            out.storeBytes(of: UInt32(unit.count).bigEndian, as: UInt32.self)
            (out + 4).copyMemory(from: source + unit.lowerBound, byteCount: unit.count)
            out += 4 + unit.count
        }
        var timing = CMSampleTimingInfo(
            duration: .invalid, presentationTimeStamp: CMClockGetTime(CMClockGetHostTimeClock()), decodeTimeStamp: .invalid)
        var sample: CMSampleBuffer?
        let status = CMSampleBufferCreateReady(
            allocator: nil, dataBuffer: block, formatDescription: format, sampleCount: 1, sampleTimingEntryCount: 1,
            sampleTimingArray: &timing, sampleSizeEntryCount: 1, sampleSizeArray: &size, sampleBufferOut: &sample)
        return status == noErr ? sample : nil
    }
}
