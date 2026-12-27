import os

/// 解码线程写、声卡线程读的双声道缓冲，兼管声卡里的余量。
///
/// 电脑端每 20 ms 一起发两包，余量要撑得过这段时间，还要留出等重发的时间。空了以后先垫一段静音把余量补回来，
/// 否则之后每个包都压着点，会一直断断续续。丢包的处理见原生层 `audio.rs`。
nonisolated final class AudioRing: @unchecked Sendable {
    static let rate = 48_000
    static let framesPerMs = rate / 1000
    /// 电脑端每隔这么久一起发两包。
    private static let pairMs = 20

    private struct State {
        var samples = [Float](repeating: 0, count: 2 * AudioRing.rate)
        var read = 0
        var count = 0
        /// 声卡每次取走多少，锁屏或换设备后会变。
        var burst = 5 * AudioRing.framesPerMs
        var extraMs = 0
        /// 还没开始，或者断过：下次写入前要垫静音。
        var broke = true

        /// 声卡取走一块以后至少还要留够下一块。
        var reserveMs: Int { max(8, (burst + AudioRing.framesPerMs - 1) / AudioRing.framesPerMs + 4) }
        var target: Int { (AudioRing.pairMs + reserveMs + 12 + extraMs) * AudioRing.framesPerMs }

        mutating func append(_ frames: Int, _ sample: (Int) -> (Float, Float)) {
            let capacity = samples.count / 2
            for i in 0..<min(frames, capacity - count) {
                let at = 2 * ((read + count) % capacity)
                (samples[at], samples[at + 1]) = sample(i)
                count += 1
            }
        }
    }
    private let state = OSAllocatedUnfairLock(uncheckedState: State())

    var buffered: Int { state.withLockUnchecked { $0.count } }
    var target: Int { state.withLockUnchecked { $0.target } }

    /// 还能等多少毫秒，再等声音就断了。
    var spareMs: Int {
        state.withLockUnchecked { min(max($0.count / Self.framesPerMs - $0.reserveMs, 0), 100) }
    }

    /// 余量比平时多留多少毫秒，由原生层按丢包情况决定。
    func deepen(_ ms: Int) { state.withLockUnchecked { $0.extraMs = ms } }

    /// 放不下时返回 false，什么也不写，稍后再试。
    func write(_ left: UnsafePointer<Float>, _ right: UnsafePointer<Float>, frames: Int) -> Bool {
        state.withLockUnchecked { s in
            if s.broke, s.count < 5 * Self.framesPerMs {
                s.append(s.target - frames - s.count) { _ in (0, 0) }
            }
            s.broke = false
            guard s.count == 0 || s.count + frames <= s.target else { return false }
            s.append(frames) { (left[$0], right[$0]) }
            return true
        }
    }

    /// 声卡线程调用，不分配内存。
    func read(_ left: UnsafeMutablePointer<Float>, _ right: UnsafeMutablePointer<Float>, frames: Int) {
        state.withLockUnchecked { s in
            let capacity = s.samples.count / 2
            let ready = min(frames, s.count)
            for i in 0..<ready {
                let at = 2 * ((s.read + i) % capacity)
                left[i] = s.samples[at]
                right[i] = s.samples[at + 1]
            }
            for i in ready..<max(ready, frames) {
                left[i] = 0
                right[i] = 0
            }
            s.read = (s.read + ready) % capacity
            s.count -= ready
            if ready < frames { s.broke = true }
            // 变大时马上跟上，变小时慢慢减，偶尔一次小块不算
            s.burst = min(max(frames, s.burst - s.burst / 64), 50 * Self.framesPerMs)
        }
    }
}
