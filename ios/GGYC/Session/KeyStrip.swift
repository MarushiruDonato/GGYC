import SwiftUI

/// 键盘上方的一排：电脑专用按键、组合键，以及直接输入和草稿两种打字方式。
struct KeyStrip: View {
    private enum Mode { case keys, direct, draft }
    private static let keys: [(String, Int)] = [
        ("Esc", Hid.esc), ("Tab", Hid.tab), ("Ctrl", Hid.ctrl), ("Alt", Hid.alt), ("Shift", Hid.shift), ("Win", Hid.win),
        ("←", 80), ("↑", 82), ("↓", 81), ("→", 79), ("Del", Hid.delete), ("Home", 74), ("End", 77), ("PgUp", 75), ("PgDn", 78),
    ] + (1...12).map { ("F\($0)", 57 + $0) }
    private static let chords: [(String, [Int])] = [
        ("Alt + Tab", [Hid.alt, Hid.tab]), ("Win + D", [Hid.win, 7]), ("Win + E", [Hid.win, 8]), ("Win + R", [Hid.win, 21]),
        ("Win + L", [Hid.win, 15]), ("Ctrl + Shift + Esc", [Hid.ctrl, Hid.shift, Hid.esc]), ("Ctrl + A", [Hid.ctrl, 4]),
        ("Ctrl + C", [Hid.ctrl, 6]), ("Ctrl + V", [Hid.ctrl, 25]), ("Alt + F4", [Hid.alt, 61]),
    ]

    let router: InputRouter
    let haptics: Bool
    let ready: Bool
    let toast: (String) -> Void
    let close: () -> Void
    @State private var mode: Mode
    @State private var combo: Bool
    @State private var focused = true
    @State private var composing = ""
    @State private var draft = ""
    @State private var pressed = 0
    @FocusState private var drafting: Bool

    init(router: InputRouter, ime: Bool, haptics: Bool, ready: Bool, toast: @escaping (String) -> Void, close: @escaping () -> Void) {
        self.router = router
        self.haptics = haptics
        self.ready = ready
        self.toast = toast
        self.close = close
        _mode = State(initialValue: ime ? .direct : .keys)
        _combo = State(initialValue: !ime)
    }

    private func act(_ action: () -> Void) {
        pressed += 1
        action()
    }

    var body: some View {
        HStack(spacing: 6) {
            if mode == .draft { drafts } else { strip }
            icon("关闭键盘", "xmark", "close-keyboard", close)
        }
        .padding(6)
        .glassEffect(.regular, in: .rect(cornerRadius: 24))
        .padding(.horizontal, 8).padding(.bottom, 6)
        .background(alignment: .leading) {
            if mode == .direct {
                RemoteEditorView(router: router, ready: ready, focused: $focused, composing: $composing, problem: toast)
                    .frame(width: 1, height: 1)
            }
        }
        .sensoryFeedback(.impact(weight: .light), trigger: pressed) { _, _ in haptics }
        .onDisappear { router.release() }
    }

    @ViewBuilder private var strip: some View {
        let typing = mode == .direct && focused
        icon(typing ? "收起输入法" : "打开输入法", typing ? "keyboard.chevron.compact.down" : "keyboard", "toggle-ime") {
            if mode == .keys {
                focused = true
                mode = .direct
            } else {
                focused.toggle()
            }
        }
        if !composing.isEmpty {
            Text(composing).font(.subheadline).foregroundStyle(Color.brandCyan).lineLimit(1).frame(maxWidth: 110)
        }
        if ready {
            ScrollView(.horizontal) {
                HStack(spacing: 5) {
                    if combo {
                        ForEach(Self.chords, id: \.0) { title, keys in cap(title) { router.chord(keys) } }
                    } else {
                        ForEach(Self.keys, id: \.1) { title, hid in
                            let latch = router.modifiers[hid]
                            cap(title, latch: latch) {
                                if (Hid.ctrl...Hid.win).contains(hid) { router.modifier(hid) } else { router.tap(hid) }
                            }
                        }
                    }
                }
            }
            .scrollIndicators(.hidden).clipShape(.capsule)
            if router.textSender != nil {
                icon("草稿", draft.isEmpty ? "square.and.pencil" : "square.and.pencil.circle.fill", "draft") {
                    router.release()
                    mode = .draft
                    drafting = true
                }
            }
            icon(combo ? "单个按键" : "组合键", combo ? "keyboard.badge.ellipsis" : "command", "toggle-combo") { combo.toggle() }
            icon("释放全部按键", "arrow.counterclockwise", "release") { router.release() }
        } else {
            Text("画面恢复后可继续输入").font(.footnote).foregroundStyle(.secondary).frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    @ViewBuilder private var drafts: some View {
        icon("直接输入", "arrow.uturn.backward", "direct") {
            focused = true
            mode = .direct
        }
        TextField("在这里听写或打字，再一起发送", text: $draft, axis: .vertical)
            .lineLimit(1...3).font(.subheadline).focused($drafting)
            .padding(.horizontal, 12).padding(.vertical, 9).background(.white.opacity(0.1), in: .rect(cornerRadius: 16))
            .accessibilityIdentifier("draft-field")
        Button(ready ? "上屏" : "恢复中") { act(submit) }
            .buttonStyle(.glassProminent).disabled(!ready || draft.isEmpty)
    }

    private func submit() {
        if draft.utf16.count > RemoteEditor.maxLength {
            toast("草稿超过 \(RemoteEditor.maxLength) 个字符，请分段上屏")
        } else if router.textSender == nil || !router.modifiers.isEmpty || !router.type(draft) {
            toast("草稿未发送，请检查连接或分段输入")
        } else {
            draft = ""
        }
    }

    private func cap(_ title: String, latch: Latch? = nil, action: @escaping () -> Void) -> some View {
        Button { act(action) } label: {
            Text(title).font(.footnote.weight(.semibold)).padding(.horizontal, 10).frame(minWidth: 40, minHeight: 38)
                .background(latch == nil ? AnyShapeStyle(.white.opacity(0.12)) : AnyShapeStyle(Color.accentColor), in: .rect(cornerRadius: 12))
                .overlay(alignment: .topTrailing) {
                    if latch == .locked { Image(systemName: "lock.fill").font(.system(size: 8)).padding(4) }
                }
        }
        .buttonStyle(.plain).foregroundStyle(.white)
        .accessibilityAddTraits(latch == nil ? [] : .isSelected)
    }

    private func icon(_ title: String, _ symbol: String, _ id: String, _ action: @escaping () -> Void) -> some View {
        Button(title, systemImage: symbol) { act(action) }
            .labelStyle(.iconOnly).foregroundStyle(.white).frame(width: 38, height: 38).contentShape(.rect)
            .buttonStyle(.plain).accessibilityIdentifier(id)
    }
}
