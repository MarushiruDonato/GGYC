import os

/// 解码线程写、声卡线程读的双声道缓冲。攒够一点再开始放，断供后重新攒并加深一档，积压太多时丢掉旧的。
nonisolated final class AudioRing: @unchecked Sendable {
    static let rate = 48_000
    private static let step = rate / 100
    private static let deepest = 8 * step
    /// 比目标多出这么多才丢，正常的到达抖动不会触发。
    private static let slack = 6 * step

    private struct State {
        var samples = [Float](repeating: 0, count: 2 * AudioRing.rate)
        var read = 0
        var count = 0
        var target = 2 * AudioRing.step
        var playing = false
    }
    private let state = OSAllocatedUnfairLock(uncheckedState: State())

    var buffered: Int { state.withLockUnchecked { $0.count } }

    func write(_ left: UnsafePointer<Float>, _ right: UnsafePointer<Float>, frames: Int) {
        state.withLockUnchecked { s in
            let capacity = s.samples.count / 2
            for i in 0..<min(frames, capacity) {
                let at = (s.read + s.count) % capacity
                s.samples[2 * at] = left[i]
                s.samples[2 * at + 1] = right[i]
                if s.count < capacity { s.count += 1 } else { s.read = (s.read + 1) % capacity }
            }
            let extra = s.count - s.target
            if extra > Self.slack {
                s.read = (s.read + extra) % capacity
                s.count = s.target
            }
        }
    }

    /// 声卡线程调用，不分配内存。
    func read(_ left: UnsafeMutablePointer<Float>, _ right: UnsafeMutablePointer<Float>, frames: Int) {
        state.withLockUnchecked { s in
            let capacity = s.samples.count / 2
            if !s.playing, s.count >= max(s.target, frames) { s.playing = true }
            let ready = s.playing ? min(frames, s.count) : 0
            for i in 0..<ready {
                let at = (s.read + i) % capacity
                left[i] = s.samples[2 * at]
                right[i] = s.samples[2 * at + 1]
            }
            for i in ready..<max(ready, frames) {
                left[i] = 0
                right[i] = 0
            }
            s.read = (s.read + ready) % capacity
            s.count -= ready
            if s.playing, ready < frames {
                s.playing = false
                s.target = min(s.target + Self.step, Self.deepest)
            }
        }
    }
}
