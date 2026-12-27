import QuartzCore

/// 松手后的惯性滚动，减速和系统的滚动列表一致。
final class Fling {
    /// 每过 1 毫秒剩下的速度比例，与 `UIScrollView.DecelerationRate.normal` 相同。
    private static let rate = 0.998
    static let slowest: CGFloat = 50, fastest: CGFloat = 8000

    private var link: CADisplayLink?
    private var speed: CGFloat = 0
    private var last: CFTimeInterval = 0
    private var scroll: (CGFloat) -> Bool = { _ in false }

    var running: Bool { link != nil }

    /// `scroll` 收到这一帧移动的距离，返回 false 就停下。
    func start(_ velocity: CGFloat, scroll: @escaping (CGFloat) -> Bool) {
        stop()
        guard abs(velocity) >= Self.slowest else { return }
        speed = min(Self.fastest, max(-Self.fastest, velocity))
        self.scroll = scroll
        last = CACurrentMediaTime()
        let link = CADisplayLink(target: self, selector: #selector(tick))
        link.add(to: .main, forMode: .common)
        self.link = link
    }

    @objc private func tick() {
        let now = CACurrentMediaTime(), elapsed = max(0, now - last)
        last = now
        let next = speed * pow(Self.rate, elapsed * 1000)
        // 指数减速走过的距离
        let distance = (next - speed) / (log(Self.rate) * 1000)
        speed = next
        if !scroll(distance) || abs(speed) < 10 { stop() }
    }

    func stop() {
        link?.invalidate()
        link = nil
        scroll = { _ in false }
    }
}
