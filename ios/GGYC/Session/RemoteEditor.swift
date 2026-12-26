import SwiftUI
import UIKit

/// 看不见的输入框，只保存正在组词的内容。组好的字立即发给电脑，不读取电脑上的文字。
final class RemoteEditor: UITextView, UITextViewDelegate {
    static let maxLength = 1024
    private let router: InputRouter
    private let keys: HardwareKeys
    var onComposition: (String) -> Void = { _ in }
    var onFocus: (Bool) -> Void = { _ in }
    var onProblem: (String) -> Void = { _ in }
    /// 画面恢复期间保留键盘，但不接受输入。
    var ready = true { didSet { if !ready { clear() } } }
    private var physical: Bool?
    private var dictation: DispatchWorkItem?

    init(router: InputRouter) {
        self.router = router
        keys = HardwareKeys(router: router)
        super.init(frame: .zero, textContainer: nil)
        delegate = self
        autocorrectionType = .no
        autocapitalizationType = .none
        spellCheckingType = .no
        smartQuotesType = .no
        smartDashesType = .no
        smartInsertDeleteType = .no
        inlinePredictionType = .no
        inputAssistantItem.leadingBarButtonGroups = []
        inputAssistantItem.trailingBarButtonGroups = []
        tintColor = .clear
        textColor = .clear
        backgroundColor = .clear
        accessibilityIdentifier = "remote-editor"
        accessibilityLabel = "输入到电脑"
        updateMode()
    }

    required init?(coder: NSCoder) { fatalError() }

    /// 组合键按下后，或电脑不支持直接输入文字时，换成不组词的键盘。
    func updateMode() {
        let next = !router.modifiers.isEmpty || router.textSender == nil
        guard physical != next else { return }
        physical = next
        clear()
        keyboardType = next ? .asciiCapable : .default
        if isFirstResponder { reloadInputViews() }
    }

    func clear() {
        dictation?.cancel()
        if markedTextRange != nil { unmarkText() }
        if !text.isEmpty { text = "" }
        onComposition("")
    }

    /// 一直报告有内容，键盘才会在按住退格时连发。
    override var hasText: Bool { true }

    override func deleteBackward() {
        if text.isEmpty {
            if ready { router.tap(Hid.backspace) }
        } else {
            super.deleteBackward()
        }
    }

    func textView(_ view: UITextView, shouldChangeTextIn range: NSRange, replacementText text: String) -> Bool {
        guard ready else { return false }
        if text == "\n", markedTextRange == nil {
            submit()
            router.tap(Hid.enter)
            return false
        }
        return true
    }

    func textViewDidChange(_ view: UITextView) {
        dictation?.cancel()
        if let range = markedTextRange {
            return onComposition(text(in: range) ?? "")
        }
        // 听写会反复改写同一段文字，停顿后再发
        if textInputMode?.primaryLanguage == "dictation" {
            onComposition(text)
            let work = DispatchWorkItem { [weak self] in self?.submit() }
            dictation = work
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.8, execute: work)
            return
        }
        submit()
    }

    private func submit() {
        let value = text ?? ""
        clear()
        guard !value.isEmpty, ready else { return }
        if value.utf16.count > Self.maxLength {
            onProblem("这段文字太长，请分段输入")
        } else if !router.type(value) {
            onProblem(router.textSender == nil ? "请更新电脑端 GG远程，以便直接输入中文"
                : router.modifiers.isEmpty ? "文字未发送，请检查连接或分段输入" : "请先释放组合键，再输入文字")
        }
    }

    override func becomeFirstResponder() -> Bool {
        let result = super.becomeFirstResponder()
        if result { onFocus(true) }
        return result
    }

    override func resignFirstResponder() -> Bool {
        keys.releaseAll()
        clear()
        let result = super.resignFirstResponder()
        if result { onFocus(false) }
        return result
    }

    // 外接键盘打字仍走输入法，方便输入中文。快捷键和功能键直接发给电脑。
    private func isShortcut(_ key: UIKey) -> Bool {
        let code = key.keyCode.rawValue
        if Hid.modifiers.contains(code) { return code != 0xe1 && code != 0xe5 }
        if markedTextRange != nil { return false }
        return !key.modifierFlags.isDisjoint(with: [.control, .alternate, .command])
            || [41, 43].contains(code) || (57...82).contains(code)
    }

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        let direct = presses.filter { $0.key.map(isShortcut) ?? false }
        if ready, !direct.isEmpty { _ = keys.down(direct) }
        let rest = presses.subtracting(direct)
        if !rest.isEmpty { super.pressesBegan(rest, with: event) }
    }

    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if !keys.up(presses) { super.pressesEnded(presses, with: event) }
    }

    override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if !keys.up(presses) { super.pressesCancelled(presses, with: event) }
    }

    override func canPerformAction(_ action: Selector, withSender sender: Any?) -> Bool { false }
}

struct RemoteEditorView: UIViewRepresentable {
    let router: InputRouter
    let ready: Bool
    @Binding var focused: Bool
    @Binding var composing: String
    let problem: (String) -> Void

    func makeUIView(context: Context) -> RemoteEditor {
        let editor = RemoteEditor(router: router)
        editor.onComposition = { value in if composing != value { composing = value } }
        editor.onFocus = { value in if focused != value { focused = value } }
        editor.onProblem = problem
        DispatchQueue.main.async { if focused { _ = editor.becomeFirstResponder() } }
        return editor
    }

    func updateUIView(_ editor: RemoteEditor, context: Context) {
        let physical = !router.modifiers.isEmpty || router.textSender == nil
        let ready = ready, focused = focused
        // 切换键盘会同步触发绑定，不能放在界面更新当中
        DispatchQueue.main.async {
            _ = physical
            if editor.ready != ready { editor.ready = ready }
            editor.updateMode()
            guard editor.window != nil, editor.isFirstResponder != focused else { return }
            _ = focused ? editor.becomeFirstResponder() : editor.resignFirstResponder()
        }
    }
}
