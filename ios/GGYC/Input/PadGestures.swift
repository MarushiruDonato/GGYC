import CoreGraphics
import Foundation

/// 全屏画面和竖屏下方触控板共用的手势识别。多指抬起时不把余下的手指当新手势。
/// 不依赖触摸对象，时间由调用方给出，方便测试。
final class PadGestures {
    static let slop: CGFloat = 8
    static let doubleTap: TimeInterval = 0.3
    static let longPress: TimeInterval = 0.4
    static let tapTime: TimeInterval = 0.35
    static let triple: TimeInterval = 0.32

    let router: InputRouter
    var direct = false { didSet { if direct != oldValue { reset() } } }
    var controlling = false { didSet { if oldValue, !controlling { reset() } } }
    /// 竖屏下方的触控板不盖在画面上，缩放以画面中心为准。
    var padOnly = false
    var natural = true
    var pinch = true
    var onRightClick: (CGPoint) -> Void = { _ in }
    var onLongPress: () -> Void = {}

    private var start: TimeInterval = 0
    private var down = CGPoint.zero
    private var last = CGPoint.zero
    private var span: CGFloat = 0
    private var fingers = 0
    private var lifting = false
    private var moved = false
    private var secondTap = false
    private var rightClicked = false
    private var pendingTap: InputRouter.Tap?
    private var lastTap: TimeInterval?
    private var tap = CGPoint.zero
    private var lastTriple: TimeInterval?
    private var two = TwoFingerGesture()
    private var longPressTimer: DispatchWorkItem?
    private var releaseTimer: DispatchWorkItem?
    private var middleTimer: DispatchWorkItem?

    init(router: InputRouter) { self.router = router }

    private func after(_ delay: TimeInterval, _ work: @escaping () -> Void) -> DispatchWorkItem {
        let item = DispatchWorkItem(block: work)
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: item)
        return item
    }

    private func rightClick() {
        // 直触以第一根手指为准。另一根手指放在哪一侧、谁先抬起，都不会改变落点。
        if direct { router.direct(down) }
        router.click(1)
        rightClicked = true
        if direct { onRightClick(down) }
    }

    func reset() {
        longPressTimer?.cancel()
        releaseTimer?.cancel()
        middleTimer?.cancel()
        router.finishTap(pendingTap)
        pendingTap = nil
        if secondTap { router.button(0, false) }
        secondTap = false
        fingers = 0
        lastTap = nil
        lastTriple = nil
    }

    func cancel() {
        reset()
        router.release()
    }

    /// 按下。`points` 是现在屏幕上的全部手指，按按下的先后排列。
    func began(_ points: [CGPoint], at time: TimeInterval) {
        guard let first = points.first else { return }
        if fingers == 0 { firstDown(first, at: time) }
        guard points.count > 1, !lifting else { return }
        longPressTimer?.cancel()
        if secondTap { router.button(0, false) }
        secondTap = false
        fingers = max(fingers, points.count)
        if points.count == 2 {
            span = max(1, distance(points))
            last = center(points)
            two.begin(last, span: span, at: time)
        } else if points.count == 3 {
            // 三指时从第一指测位移，不再与此前的双指中心比较。
            down = first
        }
    }

    private func firstDown(_ point: CGPoint, at time: TimeInterval) {
        fingers = 1
        start = time
        down = point
        last = point
        moved = false
        lifting = false
        rightClicked = false
        releaseTimer?.cancel()
        let sameSpot = hypot(point.x - tap.x, point.y - tap.y) <= (direct ? 16 : 36)
        let withinTime = lastTap.map { time - $0 <= Self.doubleTap } ?? false
        // 第二次按下不发新的按键。Windows 有些控件在第二次按下时就会打开文件。
        secondTap = controlling && withinTime && sameSpot && router.finishTap(pendingTap, keepPressed: true)
        if !secondTap { router.finishTap(pendingTap) }
        pendingTap = nil
        lastTap = nil
        // 单击等到抬起再定位，双指滚动的第一根手指不会先把远端光标移走。
        if !secondTap, direct, controlling {
            longPressTimer = after(Self.longPress) { [weak self] in
                guard let self, controlling, direct, fingers == 1, !lifting, !secondTap, !moved else { return }
                rightClick()
                onLongPress()
            }
        }
    }

    func moved(_ points: [CGPoint], at time: TimeInterval) {
        guard !lifting, fingers == points.count, !rightClicked else { return }
        if fingers == 2 { twoFingers(points, at: time) } else if let first = points.first { moveFinger(first) }
    }

    private func moveFinger(_ point: CGPoint) {
        if !moved, hypot(point.x - down.x, point.y - down.y) > Self.slop {
            moved = true
            longPressTimer?.cancel()
        }
        guard fingers == 1, controlling, moved, point != last else { return }
        if !direct {
            router.relative(point.x - last.x, point.y - last.y)
        } else if secondTap {
            router.direct(CGPoint(x: tap.x + point.x - down.x, y: tap.y + point.y - down.y))
        } else {
            router.direct(point)
        }
        last = point
    }

    /// 抬起。`points` 是抬起前屏幕上的全部手指，`left` 是还没抬起的手指数。
    func ended(_ points: [CGPoint], left: Int, at time: TimeInterval) {
        guard fingers > 0 else { return }
        if !lifting, fingers == 2, points.count == 2, !moved, !rightClicked { twoFingers(points, at: time) }
        guard left == 0 else { return lifting = true }
        longPressTimer?.cancel()
        let quick = time - start <= Self.tapTime
        if secondTap, let point = points.first {
            // 最后一次位移可能只在抬起时才有。先送达落点再松手，拖动不补第二击。
            moveFinger(point)
            router.button(0, false)
            if !moved, controlling, quick { router.click(0) }
        } else if !moved, !rightClicked, quick {
            tapped(points[0], at: time)
        }
        secondTap = false
        fingers = 0
    }

    private func tapped(_ point: CGPoint, at time: TimeInterval) {
        switch fingers {
        case 1 where controlling:
            if direct { router.direct(point) }
            let current = router.startTap()
            pendingTap = current
            lastTap = time
            tap = point
            releaseTimer = after(Self.doubleTap) { [weak self] in
                guard let self else { return }
                router.finishTap(current)
                pendingTap = nil
            }
        case 2 where controlling: rightClick()
        case 3:
            if let previous = lastTriple, time - previous < Self.triple {
                middleTimer?.cancel()
                lastTriple = nil
                router.view = router.view.resetZoom()
            } else {
                lastTriple = time
                middleTimer = after(Self.triple) { [weak self] in
                    guard let self else { return }
                    if controlling { router.click(2) }
                    lastTriple = nil
                }
            }
        default: break
        }
    }

    private func distance(_ p: [CGPoint]) -> CGFloat { hypot(p[1].x - p[0].x, p[1].y - p[0].y) }
    private func center(_ p: [CGPoint]) -> CGPoint { CGPoint(x: (p[0].x + p[1].x) / 2, y: (p[0].y + p[1].y) / 2) }

    private func twoFingers(_ points: [CGPoint], at time: TimeInterval) {
        let middle = center(points), current = max(1, distance(points))
        let motion = two.classify(
            middle, span: current, at: time, control: controlling, pinch: pinch, cropped: router.view.cropped)
        if two.moved { moved = true }
        if motion == .pending || motion == .ignore { return }
        let delta = CGPoint(x: middle.x - last.x, y: middle.y - last.y)
        if motion == .pinch || motion == .pan {
            let screen = router.view.screen
            let anchor = padOnly ? CGPoint(x: screen.width / 2, y: screen.height / 2) : last
            router.view = router.view.transform(factor: motion == .pinch ? current / span : 1, center: anchor, by: delta)
        } else {
            let speed: CGFloat = natural ? 3 : -3
            if motion == .wheelX { router.scroll(-delta.x * speed, 0) } else { router.scroll(0, delta.y * speed) }
        }
        span = current
        last = middle
    }
}
