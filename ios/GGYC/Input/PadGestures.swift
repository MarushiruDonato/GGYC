import CoreGraphics
import Foundation

/// 全屏画面和竖屏下方触控板共用的手势识别。多指抬起时不把余下的手指当新手势。
///
/// 直触像在平板上一样操作：单指滑动滚动手指下的内容，松手后带惯性。长按后松手是右键，按住再移动是拖拽。
/// 不依赖触摸对象，时间由调用方给出，方便测试。
final class PadGestures {
    static let slop: CGFloat = 8
    static let doubleTap: TimeInterval = 0.3
    static let longPress: TimeInterval = 0.4
    static let tapTime: TimeInterval = 0.35
    static let triple: TimeInterval = 0.32
    /// 手指划过整个画面的高度对应多少滚轮量，120 为一格。1080p 的网页大致跟手。
    private static let wheelPerScreen: CGFloat = 1300
    /// 松手前这么久内的移动用来算速度。
    private static let recent: TimeInterval = 0.1

    let router: InputRouter
    var direct = false {
        didSet {
            guard direct != oldValue else { return }
            reset()
            router.pointing = false
        }
    }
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
    /// 直触滑动选定的滚动方向，抬手前不变。
    private var scrolling: TwoFingerGesture.Motion?
    /// 直触长按已经生效，等着看是松手还是拖动。
    private var held = false
    private var dragging = false
    /// 这次触摸按停了惯性滚动，不能再当成点击。
    private var caught = false
    private var trail: [(time: TimeInterval, point: CGPoint)] = []
    private let fling = Fling()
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
        letGo()
        fling.stop()
        fingers = 0
        lastTap = nil
        lastTriple = nil
    }

    /// 松开正在拖动的左键，放弃还没定下来的长按。
    private func letGo() {
        if secondTap || dragging { router.button(0, false) }
        secondTap = false
        dragging = false
        held = false
    }

    func cancel() {
        reset()
        router.release()
    }

    /// 按下。`points` 是现在屏幕上的全部手指，按按下的先后排列。
    func began(_ points: [CGPoint], at time: TimeInterval) {
        guard let first = points.first else { return }
        if fingers == 0 {
            router.pointing = !direct
            firstDown(first, at: time)
        }
        guard points.count > 1, !lifting else { return }
        longPressTimer?.cancel()
        letGo()
        scrolling = nil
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
        caught = fling.running
        fling.stop()
        scrolling = nil
        trail = [(time, point)]
        releaseTimer?.cancel()
        let sameSpot = hypot(point.x - tap.x, point.y - tap.y) <= (direct ? 16 : 36)
        let withinTime = lastTap.map { time - $0 <= Self.doubleTap } ?? false
        // 第二次按下不发新的按键。Windows 有些控件在第二次按下时就会打开文件。
        secondTap = controlling && withinTime && sameSpot && router.finishTap(pendingTap, keepPressed: true)
        if !secondTap { router.finishTap(pendingTap) }
        pendingTap = nil
        lastTap = nil
        // 单击等到抬起再定位，双指滚动的第一根手指不会先把远端光标移走。
        if !secondTap, !caught, direct, controlling {
            longPressTimer = after(Self.longPress) { [weak self] in
                guard let self, controlling, direct, fingers == 1, !lifting, !secondTap, !moved else { return }
                held = true
                router.direct(down)
                onRightClick(down)
                onLongPress()
            }
        }
    }

    func moved(_ points: [CGPoint], at time: TimeInterval) {
        guard !lifting, fingers == points.count, !rightClicked else { return }
        if fingers == 2 { twoFingers(points, at: time) } else if let first = points.first { moveFinger(first, at: time) }
    }

    private func moveFinger(_ point: CGPoint, at time: TimeInterval) {
        trail.removeAll { time - $0.time > Self.recent }
        trail.append((time, point))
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
            slide(point)
        }
        last = point
    }

    /// 直触的单指滑动：没有长按过是滚动，长按过是拖拽。
    private func slide(_ point: CGPoint) {
        if held {
            if !dragging {
                dragging = true
                router.button(0, true)
            }
            return router.direct(point)
        }
        if scrolling == nil {
            scrolling = abs(point.x - down.x) > abs(point.y - down.y) * 1.25 ? .wheelX : .wheelY
            // 滚轮作用在光标所在的窗口
            router.direct(down)
        }
        scroll(scrolling == .wheelX ? point.x - last.x : point.y - last.y)
    }

    /// 内容跟着手指走。画面放大后手指移动同样的距离，滚得相应少一些。
    private func scroll(_ distance: CGFloat) {
        let amount = distance * Self.wheelPerScreen / router.view.height
        if scrolling == .wheelX { router.scroll(-amount, 0) } else { router.scroll(0, amount) }
    }

    private func startFling(at time: TimeInterval) {
        trail.removeAll { time - $0.time > Self.recent }
        guard let from = trail.first, let to = trail.last, time - from.time > 0.001 else { return }
        let distance = scrolling == .wheelX ? to.point.x - from.point.x : to.point.y - from.point.y
        let modified = !router.modifiers.isEmpty
        fling.start(distance / (time - from.time)) { [weak self] in
            // 滚动途中按下或松开 Ctrl 会变成缩放
            guard let self, router.modifiers.isEmpty != modified else { return false }
            scroll($0)
            return true
        }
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
            moveFinger(point, at: time)
            router.button(0, false)
            if !moved, controlling, quick { router.click(0) }
        } else if direct, controlling, fingers == 1, let point = points.first, slid(point, at: time) || held {
            if dragging { router.button(0, false) } else if held { router.click(1) } else { startFling(at: time) }
        } else if !moved, !caught, !rightClicked, quick {
            tapped(points[0], at: time)
        }
        secondTap = false
        dragging = false
        held = false
        fingers = 0
    }

    /// 最后一段位移可能只在抬起时才有，先补上再看这次有没有滑动。
    private func slid(_ point: CGPoint, at time: TimeInterval) -> Bool {
        moveFinger(point, at: time)
        return moved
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
            middle, span: current, at: time, control: controlling, pinch: pinch, cropped: router.view.cropped,
            panAtOnce: direct)
        if two.moved { moved = true }
        if motion == .pending || motion == .ignore { return }
        let delta = CGPoint(x: middle.x - last.x, y: middle.y - last.y)
        if motion == .pinch || motion == .pan {
            let screen = router.view.screen
            let anchor = padOnly ? CGPoint(x: screen.width / 2, y: screen.height / 2) : last
            router.view = router.view.transform(factor: motion == .pinch ? current / span : 1, center: anchor, by: delta)
        } else {
            if direct, scrolling == nil {
                scrolling = motion
                router.direct(down)
            }
            let speed: CGFloat = natural ? 3 : -3
            if motion == .wheelX { router.scroll(-delta.x * speed, 0) } else { router.scroll(0, delta.y * speed) }
        }
        span = current
        last = middle
    }
}
