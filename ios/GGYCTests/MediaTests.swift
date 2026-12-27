import CoreMedia
import Foundation
import Testing

@MainActor struct MediaTests {
    @Test func startCodesOfBothLengthsAreSplitAndPaddingIsDropped() {
        let bytes: [UInt8] = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 0, 1, 0x65, 9, 0, 0, 3, 1]
        bytes.withUnsafeBytes { data in
            let unit = AccessUnit(data, hevc: false)
            #expect(unit.units.map { Array(bytes[$0]) } == [[0x67, 1, 2], [0x68, 3], [0x65, 9, 0, 0, 3, 1]])
            #expect(unit.parameterSets() == [[0x67, 1, 2], [0x68, 3]])
        }
    }

    @Test func anIncompleteParameterSetIsNotUsed() {
        let bytes: [UInt8] = [0, 0, 1, 0x40, 1, 5, 0, 0, 1, 0x42, 1, 6]
        bytes.withUnsafeBytes { #expect(AccessUnit($0, hevc: true).parameterSets() == nil) }
    }

    @Test func theRingStartsWithSilenceToTheTargetAndRefillsAfterRunningDry() {
        let ring = AudioRing()
        let packet = [Float](repeating: 0.5, count: 480)
        var left = [Float](repeating: 1, count: 240), right = left
        #expect(ring.spareMs == 0)
        #expect(ring.write(packet, packet, frames: 480))
        #expect(ring.buffered == ring.target)
        #expect(!ring.write(packet, packet, frames: 480), "满了要等声卡取走")
        ring.read(&left, &right, frames: 240)
        #expect(left.allSatisfy { $0 == 0 }, "先放垫的静音")
        let before = ring.spareMs
        #expect(before > 15)
        ring.read(&left, &right, frames: 240)
        #expect(ring.spareMs == before - 5)
        while ring.buffered > 0 { ring.read(&left, &right, frames: min(240, ring.buffered)) }
        #expect(left[0] == 0.5)
        // 正好取空还没断，接着写不垫静音；再取就断了
        #expect(ring.write(packet, packet, frames: 480))
        #expect(ring.buffered == 480)
        for _ in 0..<3 { ring.read(&left, &right, frames: 240) }
        #expect(ring.write(packet, packet, frames: 480))
        #expect(ring.buffered == ring.target)
    }

    @Test func theRingGoesDeeperWhenAskedOrWhenTheOutputTakesBiggerBlocks() {
        let ring = AudioRing(), normal = ring.target
        ring.deepen(30)
        #expect(ring.target == normal + 30 * AudioRing.framesPerMs)
        ring.deepen(0)
        var left = [Float](repeating: 0, count: 1024), right = left
        ring.read(&left, &right, frames: 1024)
        let deep = ring.target
        #expect(deep > normal)
        ring.read(&left, &right, frames: 240)
        #expect(ring.target > normal, "偶尔一次小块不马上变浅")
        for _ in 0..<400 { ring.read(&left, &right, frames: 240) }
        #expect(ring.target < deep)
    }

    /// 素材由 scripts/test-host.sh 生成，没有时跳过。
    @Test(.enabled(if: FileManager.default.fileExists(atPath: Self.media + "/a.opus")))
    func realOpusPacketsDecodeToSound() throws {
        let data = try Data(contentsOf: URL(filePath: Self.media + "/a.opus"))
        var packets: [Data] = [], packet = Data(), at = 0
        while at + 27 < data.count {
            let count = Int(data[at + 26])
            var body = at + 27 + count
            for size in data[(at + 27)..<(at + 27 + count)] {
                packet += data[body..<(body + Int(size))]
                body += Int(size)
                if size < 255 {
                    packets.append(packet)
                    packet = Data()
                }
            }
            at = body
        }
        // 第 30 包、第 40 和 41 包丢了，原生层会换成只有首字节的补偿包
        let decoder = try OpusDecoder()
        var loudness: [Float] = []
        for (i, packet) in packets.dropFirst(2).prefix(100).enumerated() {
            let lost = [30, 40, 41].contains(i)
            let data = lost ? Data([packet[packet.startIndex] & 0xfc]) : packet
            let pcm = data.withUnsafeBytes { decoder.decode($0) }
            // 解码器自己会从第一包开头去掉 2.5 ms
            if i > 0 { #expect(pcm.frameLength == 480, "补上以后总时长不变") }
            let samples = UnsafeBufferPointer(start: pcm.floatChannelData?[0], count: Int(pcm.frameLength))
            loudness.append((samples.reduce(0) { $0 + $1 * $1 } / 480).squareRoot())
        }
        let normal = loudness[50]
        #expect(normal > 0.03)
        for value in loudness.dropFirst(10) { #expect(value > normal * 0.5 && value < normal * 1.5) }
    }

    nonisolated static let media = ProcessInfo.processInfo.environment["GGYC_TEST_MEDIA"] ?? "/nonexistent"
}
