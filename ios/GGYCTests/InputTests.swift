import CoreGraphics
import Testing

@MainActor final class Recorder {
    var events: [[Int32]] = []
    lazy var router = InputRouter(sensitivity: 1) { [unowned self] in
        events.append([$0, $1, $2])
        return true
    }
    lazy var pad: PadGestures = {
        let pad = PadGestures(router: router)
        pad.controlling = true
        return pad
    }()
    /// 只看鼠标键、滚轮和按键，不看移动。
    var actions: [[Int32]] { events.filter { $0[0] != 1 } }

    init() {
        router.view.screen = CGSize(width: 800, height: 450)
    }

    func tap(_ points: [CGPoint], at time: Double) {
        for i in points.indices { pad.began(Array(points[...i]), at: time) }
        for i in points.indices.reversed() { pad.ended(Array(points[...i]), left: i, at: time + 0.05) }
    }
}

@MainActor struct InputTests {
    private let left: [[Int32]] = [[2, 0, 1], [2, 0, 0]]

    @Test func aSingleTapClicksOnceAndReleasesByItself() async throws {
        let r = Recorder()
        r.tap([CGPoint(x: 100, y: 100)], at: 1)
        #expect(r.actions == [[2, 0, 1]])
        try await Task.sleep(for: .milliseconds(450))
        #expect(r.actions == left)
    }

    @Test func aDoubleTapSendsTwoClicks() {
        let r = Recorder()
        r.tap([CGPoint(x: 100, y: 100)], at: 1)
        r.tap([CGPoint(x: 104, y: 100)], at: 1.15)
        #expect(r.actions == left + left)
    }

    @Test func holdingTheSecondTapDragsWithoutAnExtraClick() {
        let r = Recorder()
        r.tap([CGPoint(x: 100, y: 100)], at: 1)
        r.pad.began([CGPoint(x: 100, y: 100)], at: 1.15)
        r.pad.moved([CGPoint(x: 160, y: 100)], at: 1.2)
        #expect(r.actions == [[2, 0, 1]])
        r.pad.ended([CGPoint(x: 180, y: 100)], left: 0, at: 1.4)
        #expect(r.actions == left)
        #expect(r.events.last == [2, 0, 0])
    }

    @Test func twoFingerTapIsARightClickAtTheFirstFinger() {
        let r = Recorder()
        r.pad.direct = true
        r.tap([CGPoint(x: 200, y: 225), CGPoint(x: 300, y: 225)], at: 1)
        #expect(r.actions == [[2, 1, 1], [2, 1, 0]])
        #expect(r.events.first == [1, 16384, 32768])
    }

    @Test func longPressInDirectModeRightClicksWhereTheFingerIs() async throws {
        let r = Recorder()
        r.pad.direct = true
        r.pad.began([CGPoint(x: 400, y: 225)], at: 1)
        try await Task.sleep(for: .milliseconds(550))
        r.pad.ended([CGPoint(x: 400, y: 225)], left: 0, at: 1.55)
        #expect(r.actions == [[2, 1, 1], [2, 1, 0]])
    }

    @Test func holdingThenMovingInDirectModeDragsFromWhereTheFingerWentDown() async throws {
        let r = Recorder()
        r.pad.direct = true
        var held = 0
        r.pad.onLongPress = { held += 1 }
        func hold() async throws {
            r.events = []
            r.pad.began([CGPoint(x: 200, y: 225)], at: 1)
            try await Task.sleep(for: .milliseconds(480))
            #expect(r.actions.isEmpty, "还没松手时不按键")
            r.pad.moved([CGPoint(x: 300, y: 225)], at: 1.6)
        }
        try await hold()
        r.pad.ended([CGPoint(x: 400, y: 225)], left: 0, at: 1.8)
        #expect(r.actions == left)
        #expect(r.events[r.events.firstIndex(of: [2, 0, 1])! - 1] == [1, 16384, 32768])
        #expect(r.events.suffix(2) == [[1, 32768, 32768], [2, 0, 0]])
        // 拖到一半被打断要松开左键
        try await hold()
        r.pad.controlling = false
        #expect(r.actions == left)
        #expect(held == 2)
    }

    @Test func aDirectSwipeScrollsWhatIsUnderTheFingerAlongOneAxis() {
        let r = Recorder()
        r.pad.direct = true
        // 跟手的方向和“自然滚动”设置无关
        for natural in [true, false] {
            r.pad.natural = natural
            r.router.release()
            r.events = []
            r.pad.began([CGPoint(x: 200, y: 112.5)], at: 1)
            r.pad.moved([CGPoint(x: 203, y: 162.5)], at: 1.05)
            // 选定方向后，斜着走也只滚这一个方向
            r.pad.moved([CGPoint(x: 300, y: 212.5)], at: 1.1)
            r.pad.ended([CGPoint(x: 300, y: 212.5)], left: 0, at: 1.5)
            #expect(r.events.first == [1, 16384, 16384])
            let wheel = r.events.dropFirst()
            #expect(wheel.allSatisfy { $0[0] == 3 && $0[1] == 0 && $0[2] > 0 })
            #expect(wheel.reduce(0) { $0 + $1[2] } == 100 * 1300 / 450)
        }
        // 手指向左即向右滚。最后一段只在抬手时才有，也不会变成点击
        r.events = []
        r.pad.began([CGPoint(x: 400, y: 225)], at: 3)
        r.pad.ended([CGPoint(x: 250, y: 230)], left: 0, at: 3.05)
        #expect(r.events.map { $0[0] } == [1, 3])
        #expect(r.events[1][1] > 0 && r.events[1][2] == 0)
        r.pad.reset()
    }

    @Test func aFlickKeepsScrollingUntilTouched() async throws {
        let r = Recorder()
        r.pad.direct = true
        func flick(at time: Double) {
            r.pad.began([CGPoint(x: 200, y: 100)], at: time)
            for i in 1...5 { r.pad.moved([CGPoint(x: 200, y: 100 + 20 * i)], at: time + 0.016 * Double(i)) }
            r.pad.ended([CGPoint(x: 200, y: 200)], left: 0, at: time + 0.081)
        }
        flick(at: 1)
        let lifted = r.events.count
        try await Task.sleep(for: .milliseconds(250))
        #expect(r.events.count > lifted)
        #expect(r.events.allSatisfy { $0[0] == 1 || $0[0] == 3 && $0[2] > 0 })
        // 按停不算点击
        r.pad.began([CGPoint(x: 200, y: 200)], at: 5)
        let stopped = r.events.count
        try await Task.sleep(for: .milliseconds(100))
        r.pad.ended([CGPoint(x: 200, y: 200)], left: 0, at: 5.1)
        #expect(r.events.count == stopped)
        // 按下 Ctrl 会变成缩放，要停
        flick(at: 8)
        r.router.modifier(Hid.ctrl, at: 1)
        let pressed = r.events.count
        try await Task.sleep(for: .milliseconds(150))
        #expect(r.events.count <= pressed + 1)
        // 停住再松手没有惯性
        r.router.release()
        r.pad.began([CGPoint(x: 200, y: 100)], at: 12)
        r.pad.moved([CGPoint(x: 200, y: 200)], at: 12.1)
        r.pad.ended([CGPoint(x: 200, y: 200)], left: 0, at: 12.5)
        let paused = r.events.count
        try await Task.sleep(for: .milliseconds(100))
        #expect(r.events.count == paused)
    }

    @Test func zoomedInDirectModePansWithTwoFingersAtOnce() {
        for direct in [true, false] {
            let r = Recorder()
            r.pad.direct = direct
            r.router.view.zoom = 2
            r.pad.began([CGPoint(x: 300, y: 200)], at: 1)
            r.pad.began([CGPoint(x: 300, y: 200), CGPoint(x: 400, y: 200)], at: 1.01)
            r.pad.moved([CGPoint(x: 300, y: 230), CGPoint(x: 400, y: 230)], at: 1.05)
            #expect((r.router.view.pan.y == 30) == direct)
            #expect(r.events.isEmpty == direct)
        }
    }

    @Test func theCursorShowsInDirectModeOnlyWhileAnotherPointerIsInUse() {
        let r = Recorder()
        r.tap([CGPoint(x: 100, y: 100)], at: 1)
        #expect(r.router.pointing)
        r.pad.direct = true
        #expect(!r.router.pointing)
        r.router.pointing = true
        r.tap([CGPoint(x: 100, y: 100)], at: 3)
        #expect(!r.router.pointing)
    }

    @Test func twoFingersScrollAndLiftingOneDoesNotMoveThePointer() {
        let r = Recorder()
        r.pad.began([CGPoint(x: 100, y: 100)], at: 1)
        r.pad.began([CGPoint(x: 100, y: 100), CGPoint(x: 180, y: 100)], at: 1.01)
        for y in stride(from: 110, through: 150, by: 10) {
            r.pad.moved([CGPoint(x: 100, y: y), CGPoint(x: 180, y: y)], at: 1.1)
        }
        r.pad.ended([CGPoint(x: 100, y: 150), CGPoint(x: 180, y: 150)], left: 1, at: 1.2)
        r.pad.moved([CGPoint(x: 300, y: 300)], at: 1.3)
        r.pad.ended([CGPoint(x: 300, y: 300)], left: 0, at: 1.4)
        #expect(r.events.allSatisfy { $0[0] == 3 && $0[1] == 0 && $0[2] > 0 })
        #expect(r.events.reduce(0) { $0 + $1[2] } == 150)
    }

    @Test func pinchZoomsAndTripleDoubleTapRestores() {
        let r = Recorder()
        r.pad.began([CGPoint(x: 380, y: 225)], at: 1)
        r.pad.began([CGPoint(x: 380, y: 225), CGPoint(x: 420, y: 225)], at: 1.01)
        for spread in stride(from: 30, through: 80, by: 10) {
            r.pad.moved([CGPoint(x: 400 - spread, y: 225), CGPoint(x: 400 + spread, y: 225)], at: 1.1)
        }
        r.pad.ended([CGPoint(x: 320, y: 225), CGPoint(x: 480, y: 225)], left: 0, at: 1.5)
        #expect(r.router.view.zoom > 1.5)
        #expect(r.events.isEmpty)
        let three = [CGPoint(x: 100, y: 100), CGPoint(x: 150, y: 100), CGPoint(x: 200, y: 100)]
        r.tap(three, at: 3)
        r.tap(three, at: 3.2)
        #expect(r.router.view.zoom == 1)
        #expect(r.events.isEmpty)
    }

    @Test func watchingNeverSendsInput() {
        let r = Recorder()
        r.pad.controlling = false
        r.tap([CGPoint(x: 100, y: 100)], at: 1)
        r.tap([CGPoint(x: 100, y: 100), CGPoint(x: 200, y: 100)], at: 2)
        #expect(r.events.isEmpty)
    }

    @Test func aModifierAppliesToTheNextKeyOnlyUnlessLocked() {
        let r = Recorder()
        r.router.modifier(Hid.ctrl, at: 1)
        r.router.tap(6)
        #expect(r.actions == [[4, 0xe0, 1], [4, 6, 1], [4, 6, 0], [4, 0xe0, 0]])
        r.router.modifier(Hid.ctrl, at: 5)
        r.router.modifier(Hid.ctrl, at: 5.2)
        r.router.tap(6)
        #expect(r.router.modifiers == [Hid.ctrl: .locked])
    }

    @Test func textGoesOutWholeOrNotAtAll() {
        let r = Recorder()
        #expect(!r.router.type("a中"))
        #expect(r.events.isEmpty)
        #expect(r.router.type("A"))
        #expect(r.actions == [[4, 0xe1, 1], [4, 4, 1], [4, 4, 0], [4, 0xe1, 0]])
        var sent = ""
        r.router.textSender = {
            sent += $0
            return true
        }
        #expect(r.router.type("你好"))
        #expect(sent == "你好")
    }

    @Test func zoomKeepsThePointUnderTheFingersInPlace() {
        var view = Viewport()
        view.screen = CGSize(width: 800, height: 450)
        let point = CGPoint(x: 600, y: 300)
        let before = CGPoint(x: (point.x - view.left) / view.width, y: (point.y - view.top) / view.height)
        let next = view.transform(factor: 2, center: point, by: .zero)
        #expect(abs((point.x - next.left) / next.width - before.x) < 0.001)
        #expect(abs((point.y - next.top) / next.height - before.y) < 0.001)
    }
}
