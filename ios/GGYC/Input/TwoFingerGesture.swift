import Foundation

/// 先区分双指平移和捏合。手指没抬起时不改变已经选定的动作。
struct TwoFingerGesture {
    enum Motion { case pending, wheelY, wheelX, pan, pinch, ignore }

    static let slop: CGFloat = 8
    private var start = CGPoint.zero
    private var startSpan: CGFloat = 0
    private var startTime: TimeInterval = 0
    private var motion = Motion.pending
    private(set) var moved = false

    mutating func begin(_ center: CGPoint, span: CGFloat, at time: TimeInterval) {
        self = Self(start: center, startSpan: span, startTime: time)
    }

    init() {}
    private init(start: CGPoint, startSpan: CGFloat, startTime: TimeInterval) {
        (self.start, self.startSpan, self.startTime) = (start, startSpan, startTime)
    }

    mutating func classify(
        _ center: CGPoint, span: CGFloat, at time: TimeInterval, control: Bool, pinch: Bool, cropped: Bool,
        panAtOnce: Bool = false
    ) -> Motion {
        if motion != .pending { return motion }
        let dx = abs(center.x - start.x), dy = abs(center.y - start.y)
        let travel = hypot(dx, dy), spread = abs(span - startSpan)
        if travel < Self.slop, spread < Self.slop { return .pending }
        let held = !moved && time - startTime >= 0.36
        moved = true
        // 两指同向时，指距变化不会超过中心位移的两倍。多留一些余量，避免一指先动触发缩放
        let separating = spread > travel * 2.25
        let threshold = max(16, min(startSpan * 0.1, 32))
        if separating, spread >= threshold {
            motion = pinch ? .pinch : .ignore
        } else if separating || travel < Self.slop {
            motion = .pending
        } else if !control || (cropped && (panAtOnce || (pinch && held))) {
            // 直触已经用单指滚动，放大后双指滑动直接平移，不用先停一下
            motion = .pan
        } else {
            motion = dx > dy * 1.25 ? .wheelX : .wheelY
        }
        return motion
    }
}
