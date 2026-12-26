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

    @Test func theRingWaitsForDataAndCatchesUpAfterABacklog() {
        let ring = AudioRing()
        let packet = [Float](repeating: 0.5, count: 480)
        var left = [Float](repeating: 1, count: 240), right = left
        ring.write(packet, packet, frames: 480)
        ring.read(&left, &right, frames: 240)
        #expect(left.allSatisfy { $0 == 0 })
        ring.write(packet, packet, frames: 480)
        ring.read(&left, &right, frames: 240)
        #expect(left.allSatisfy { $0 == 0.5 })
        for _ in 0..<40 { ring.write(packet, packet, frames: 480) }
        #expect(ring.buffered <= 8 * 480)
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
        let decoder = try OpusDecoder(), ring = AudioRing()
        var frames = 0
        for packet in packets.dropFirst(2).prefix(100) {
            frames += packet.withUnsafeBytes { decoder.decode($0, into: ring) }
        }
        #expect(abs(frames - 48_000) <= 960)
        var left = [Float](repeating: 0, count: 480), right = left
        ring.read(&left, &right, frames: 480)
        #expect(left.map(abs).max()! > 0.05)
    }

    nonisolated static let media = ProcessInfo.processInfo.environment["GGYC_TEST_MEDIA"] ?? "/nonexistent"
}
