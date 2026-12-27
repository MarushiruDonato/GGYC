import Foundation
import Observation

/// USB HID 键码。外接键盘、快捷键和旧版主机都用物理键码。
enum Hid {
    static let ctrl = 0xe0, shift = 0xe1, alt = 0xe2, win = 0xe3
    static let modifiers = 0xe0...0xe7
    static let enter = 40, esc = 41, backspace = 42, tab = 43, delete = 76

    private static let plain = Array("1234567890\n\u{1b}\u{8}\t -=[]\\ ;'`,./")
    private static let shifted = Array("!@#$%^&*()     _+{}| :\"~<>?")

    static func character(_ c: Character) -> (hid: Int, shift: Bool)? {
        if let value = c.asciiValue {
            if (97...122).contains(value) { return (4 + Int(value) - 97, false) }
            if (65...90).contains(value) { return (4 + Int(value) - 65, true) }
        }
        if let i = plain.firstIndex(of: c) { return (30 + i, false) }
        return shifted.firstIndex(of: c).map { (30 + $0, true) }
    }
}

enum Latch { case once, locked }

/// 把手势、键盘和鼠标统一换算成远端事件。
@Observable
final class InputRouter {
    /// 指针在画面里的相对位置，0 到 1。
    private(set) var x: CGFloat = 0.5
    private(set) var y: CGFloat = 0.5 { didSet { moved() } }
    var view = Viewport() { didSet { if view != oldValue { moved() } } }
    /// 画面层直接听位置变化，指针移动不经过界面更新。
    @ObservationIgnored var moved: () -> Void = {}
    /// 只有当前会话的主机明确支持文字输入时才设置，重连后重新协商。
    var textSender: ((String) -> Bool)?
    /// 直触时不画光标，除非最后用的是外接鼠标或竖屏下方的触控板。
    var pointing = false
    private(set) var modifiers: [Int: Latch] = [:]

    @ObservationIgnored var sensitivity: Double
    @ObservationIgnored private let send: (Int32, Int32, Int32) -> Bool
    @ObservationIgnored private var lastModifier = 0
    @ObservationIgnored private var lastPress: TimeInterval = 0
    @ObservationIgnored private var wheel = CGPoint.zero
    @ObservationIgnored private var heldTap: Tap?

    init(sensitivity: Double, send: @escaping (Int32, Int32, Int32) -> Bool) {
        self.sensitivity = sensitivity
        self.send = send
    }

    /// 第一次轻点立即按下。短暂保留这次按压，第二次触摸可以接手拖动。
    /// 别的输入先来时，必须在它之前松开。
    final class Tap {}

    func startTap() -> Tap {
        button(0, true)
        let tap = Tap()
        heldTap = tap
        return tap
    }

    @discardableResult
    func finishTap(_ tap: Tap?, keepPressed: Bool = false) -> Bool {
        guard let tap, tap === heldTap else { return false }
        heldTap = nil
        if !keepPressed { _ = send(2, 0, 0) }
        return true
    }

    /// 屏幕上的点对应到画面里的位置。
    func direct(_ point: CGPoint) {
        move((point.x - view.left) / view.width, (point.y - view.top) / view.height, reveal: false)
    }

    func relative(_ dx: CGFloat, _ dy: CGFloat) {
        let gain = sensitivity * (0.85 + min(hypot(dx, dy) / 16, 1.7))
        move(x + dx * gain / view.width, y + dy * gain / view.height, reveal: true)
    }

    private func move(_ toX: CGFloat, _ toY: CGFloat, reveal: Bool) {
        finishTap(heldTap)
        x = min(1, max(0, toX))
        y = min(1, max(0, toY))
        if reveal, view.cropped { view = view.reveal(x, y) }
        _ = send(1, Int32((x * 65535).rounded()), Int32((y * 65535).rounded()))
    }

    /// 0 左键，1 右键，2 中键。
    func button(_ button: Int, _ down: Bool) {
        finishTap(heldTap)
        if down { move(x, y, reveal: false) }
        _ = send(2, Int32(button), down ? 1 : 0)
    }

    func click(_ index: Int) {
        button(index, true)
        button(index, false)
    }

    func scroll(_ dx: CGFloat, _ dy: CGFloat) {
        finishTap(heldTap)
        wheel.x += dx
        wheel.y += dy
        let ix = min(32767, max(-32768, wheel.x.rounded(.towardZero)))
        let iy = min(32767, max(-32768, wheel.y.rounded(.towardZero)))
        if ix == 0, iy == 0 { return }
        wheel.x -= ix
        wheel.y -= iy
        _ = send(3, Int32(ix), Int32(iy))
    }

    func key(_ hid: Int, _ down: Bool) {
        finishTap(heldTap)
        _ = send(4, Int32(hid), down ? 1 : 0)
        guard !down, !Hid.modifiers.contains(hid) else { return }
        for (modifier, latch) in modifiers where latch == .once {
            _ = send(4, Int32(modifier), 0)
            modifiers[modifier] = nil
        }
    }

    func tap(_ hid: Int) {
        key(hid, true)
        key(hid, false)
    }

    /// 点一次作用于下一个按键，连点两次锁定，再点解除。
    func modifier(_ hid: Int, at now: TimeInterval = ProcessInfo.processInfo.systemUptime) {
        switch modifiers[hid] {
        case nil:
            key(hid, true)
            modifiers[hid] = .once
        case .once where lastModifier == hid && now - lastPress <= 0.34:
            modifiers[hid] = .locked
        default:
            key(hid, false)
            modifiers[hid] = nil
        }
        lastPress = now
        lastModifier = hid
    }

    func chord(_ keys: [Int]) {
        let held = keys.filter { modifiers[$0] == nil }
        held.forEach { key($0, true) }
        held.reversed().forEach { key($0, false) }
    }

    /// 返回整段是否都送出去了。先检查整段，避免只发出英文前缀。
    func type(_ text: String) -> Bool {
        if text.isEmpty { return true }
        finishTap(heldTap)
        // Ctrl+C 等是按键而不是文字
        if modifiers.isEmpty, let textSender { return textSender(text) }
        let keys = text.compactMap(Hid.character)
        guard keys.count == text.count else { return false }
        for (hid, shift) in keys {
            if shift { chord([Hid.shift, hid]) } else { tap(hid) }
        }
        return true
    }

    func release() {
        heldTap = nil
        modifiers = [:]
        lastModifier = 0
        wheel = .zero
        _ = send(5, 0, 0)
    }
}
