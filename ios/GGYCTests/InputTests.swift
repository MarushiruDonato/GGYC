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
