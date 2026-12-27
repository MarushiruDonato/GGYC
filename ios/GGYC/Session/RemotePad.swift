import SwiftUI
import UIKit

/// 接收触摸、外接鼠标和外接键盘。全屏时盖在画面上，竖屏时是下方的触控板。
final class RemotePad: UIView, UIGestureRecognizerDelegate, UIPointerInteractionDelegate {
    let gestures: PadGestures
    private var router: InputRouter { gestures.router }
    private var fingers: [UITouch] = []
    private var mouse: UITouch?
    private var buttons = 0
    private let keys: HardwareKeys
    private let haptic = UIImpactFeedbackGenerator(style: .medium)
    private var wheel = CGPoint.zero
    private lazy var spots = TouchSpots(on: layer)
    private var showsSpots: Bool { gestures.direct && gestures.controlling }
    /// 外接键鼠直通。
    var hardware = true { didSet { if oldValue, !hardware { releaseHardware() } } }
    var vibrate = true
    /// 打开键盘面板时由输入框接收按键。
    var wantsKeys = false { didSet { if wantsKeys != oldValue { updateFocus() } } }

    init(router: InputRouter, padOnly: Bool) {
        gestures = PadGestures(router: router)
        gestures.padOnly = padOnly
        keys = HardwareKeys(router: router)
        super.init(frame: .zero)
        isMultipleTouchEnabled = true
        backgroundColor = .clear
        gestures.onLongPress = { [weak self] in
            guard let self else { return }
            spots.hold()
            if vibrate { haptic.impactOccurred() }
        }
        addGestureRecognizer(UIHoverGestureRecognizer(target: self, action: #selector(hover)))
        let scroll = UIPanGestureRecognizer(target: self, action: #selector(wheel(_:)))
        scroll.allowedScrollTypesMask = .all
        scroll.allowedTouchTypes = []
        scroll.delegate = self
        addGestureRecognizer(scroll)
        addInteraction(UIPointerInteraction(delegate: self))
        isAccessibilityElement = true
        accessibilityIdentifier = padOnly ? "pad" : "stage"
        accessibilityLabel = padOnly ? "触控板" : "远程画面"
        accessibilityTraits = .allowsDirectInteraction
    }

    required init?(coder: NSCoder) { fatalError() }

    // MARK: 触摸

    private func points(_ event: UIEvent?) -> [CGPoint] { fingers.map { $0.location(in: self) } }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        for touch in touches.sorted(by: { $0.timestamp < $1.timestamp }) {
            if touch.type == .indirectPointer {
                mouse = touch
                pointer(touch, event)
                continue
            }
            fingers.append(touch)
            if showsSpots { spots.began(touch, at: touch.location(in: self)) }
            gestures.began(points(event), at: touch.timestamp)
        }
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        if let mouse, touches.contains(mouse) { pointer(mouse, event) }
        for touch in touches { spots.moved(touch, to: touch.location(in: self)) }
        guard let touch = touches.first(where: { $0.type != .indirectPointer }) else { return }
        gestures.moved(points(event), at: touch.timestamp)
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        if let mouse, touches.contains(mouse) {
            press(0)
            self.mouse = nil
        }
        let lifted = fingers.filter(touches.contains)
        guard let time = lifted.first?.timestamp else { return }
        let before = points(event)
        fingers.removeAll(where: touches.contains)
        lifted.forEach(spots.ended)
        gestures.ended(before, left: fingers.count, at: time)
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        fingers.removeAll(where: touches.contains)
        spots.endAll()
        mouse = nil
        buttons = 0
        gestures.cancel()
    }

    // MARK: 外接鼠标与触控板

    private var usesMouse: Bool { gestures.controlling && hardware }

    /// 上方全屏时指针位置就是画面位置；竖屏触控板上没有对应关系，只用按键和滚轮。
    private func point(_ location: CGPoint) {
        guard usesMouse else { return }
        router.pointing = true
        if !gestures.padOnly { router.direct(location) }
    }

    private func pointer(_ touch: UITouch, _ event: UIEvent?) {
        point(touch.location(in: self))
        press(event?.buttonMask.rawValue ?? 1)
    }

    private func press(_ mask: Int) {
        guard usesMouse else { return }
        // 与远端的编号对应：0 左键，1 右键，2 中键，3 后退，4 前进
        for button in 0..<5 where (mask ^ buttons) & (1 << button) != 0 {
            router.button(button, mask & (1 << button) != 0)
        }
        buttons = mask
    }

    @objc private func hover(_ recognizer: UIHoverGestureRecognizer) {
        if recognizer.state == .began || recognizer.state == .changed { point(recognizer.location(in: self)) }
    }

    @objc private func wheel(_ recognizer: UIPanGestureRecognizer) {
        guard usesMouse else { return }
        router.pointing = true
        if recognizer.state == .began { wheel = .zero }
        let total = recognizer.translation(in: self)
        // 系统已按“自然滚动”设置给出方向
        router.scroll(-(total.x - wheel.x) * 3, (total.y - wheel.y) * 3)
        wheel = total
    }

    func gestureRecognizer(
        _ recognizer: UIGestureRecognizer, shouldRecognizeSimultaneouslyWith other: UIGestureRecognizer
    ) -> Bool { true }

    /// 远端光标由画面层绘制，不再叠加系统的圆点。
    func pointerInteraction(_ interaction: UIPointerInteraction, styleFor region: UIPointerRegion) -> UIPointerStyle? {
        usesMouse && !gestures.padOnly ? .hidden() : nil
    }

    // MARK: 外接键盘

    override var canBecomeFirstResponder: Bool { wantsKeys }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        if window == nil {
            fingers = []
            spots.endAll()
            gestures.reset()
            keys.releaseAll()
        }
        updateFocus()
    }

    private func updateFocus() {
        guard window != nil else { return }
        if wantsKeys { becomeFirstResponder() } else if isFirstResponder { _ = resignFirstResponder() }
    }

    override func resignFirstResponder() -> Bool {
        keys.releaseAll()
        return super.resignFirstResponder()
    }

    private func releaseHardware() {
        keys.releaseAll()
        buttons = 0
        router.release()
    }

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if !(usesMouse && keys.down(presses)) { super.pressesBegan(presses, with: event) }
    }
    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if !keys.up(presses) { super.pressesEnded(presses, with: event) }
    }
    override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if !keys.up(presses) { super.pressesCancelled(presses, with: event) }
    }
}

/// 外接键盘。系统只报告按下和松开，长按连发要自己补。
final class HardwareKeys {
    private let router: InputRouter
    private var held: [Int] = []
    private var timer: Timer?

    init(router: InputRouter) { self.router = router }

    func down(_ presses: Set<UIPress>) -> Bool {
        let codes = presses.compactMap { $0.key.map { Int($0.keyCode.rawValue) } }
        for code in codes { down(code) }
        return !codes.isEmpty
    }

    func up(_ presses: Set<UIPress>) -> Bool {
        let codes = presses.compactMap { $0.key.map { Int($0.keyCode.rawValue) } }.filter(held.contains)
        for code in codes { up(code) }
        return !codes.isEmpty
    }

    func down(_ code: Int) {
        if !held.contains(code) { held.append(code) }
        router.key(code, true)
        timer?.invalidate()
        guard !Hid.modifiers.contains(code) else { return }
        timer = Timer.scheduledTimer(withTimeInterval: 0.4, repeats: false) { [weak self] _ in
            MainActor.assumeIsolated { self?.repeating(code) }
        }
    }

    private func repeating(_ code: Int) {
        router.key(code, true)
        timer = Timer.scheduledTimer(withTimeInterval: 0.035, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { self?.router.key(code, true) }
        }
    }

    func up(_ code: Int) {
        held.removeAll { $0 == code }
        if !Hid.modifiers.contains(code) { timer?.invalidate() }
        router.key(code, false)
    }

    func releaseAll() {
        timer?.invalidate()
        held.reversed().forEach { router.key($0, false) }
        held = []
    }
}

struct PadView: UIViewRepresentable {
    let router: InputRouter
    let settings: Settings
    let mode: ControlMode
    var padOnly = false
    let controlling: Bool
    let wantsKeys: Bool
    var onRightClick: (CGPoint) -> Void = { _ in }

    func makeUIView(context: Context) -> RemotePad { RemotePad(router: router, padOnly: padOnly) }

    func updateUIView(_ pad: RemotePad, context: Context) {
        pad.gestures.direct = mode == .direct && !padOnly
        pad.gestures.controlling = controlling && mode != .watch
        pad.gestures.natural = settings.natural
        pad.gestures.pinch = settings.pinchZoom
        pad.gestures.onRightClick = onRightClick
        pad.vibrate = settings.vibrate
        pad.hardware = settings.hardwareInput
        pad.wantsKeys = wantsKeys && controlling && settings.hardwareInput && mode != .watch
    }

    static func dismantleUIView(_ pad: RemotePad, coordinator: ()) { pad.gestures.reset() }
}
