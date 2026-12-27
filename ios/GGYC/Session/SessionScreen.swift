import SwiftUI

struct SessionScreen: View {
    @Environment(AppModel.self) private var model
    let controller: SessionController
    let state: SessionState
    let router: InputRouter
    @State private var panel = SessionPanel.none
    @State private var window = CGSize(width: 1, height: 1)
    @State private var ring: Ring?

    private struct Ring: Identifiable {
        let id = UUID()
        let point: CGPoint
    }

    private var typing: Bool { panel == .keyboard || panel == .keys }
    /// 手机竖着拿时，画面在上、触控板在下。
    private var split: Bool { window.height > window.width && window.width < 600 }
    private var streaming: Bool { state.connected || state.phase == .recovering }

    private func open(_ next: SessionPanel) {
        guard next != panel else { return }
        router.release()
        withAnimation(.snappy(duration: 0.28)) { panel = next }
    }

    var body: some View {
        ZStack {
            // 先量再忽略安全区，量到的才是包含键盘的整个窗口
            (split ? Color(uiColor: UIColor(hex: 0x0F1117)) : .black)
                .onGeometryChange(for: CGSize.self) { $0.size } action: { window = $0 }
                .ignoresSafeArea()
            if !state.terminal {
                VStack(spacing: 0) {
                    if split {
                        stage.aspectRatio(16 / 9, contentMode: .fit)
                        if typing { Spacer(minLength: 0) } else { pad }
                    } else {
                        stage.ignoresSafeArea(.container)
                    }
                    if typing, streaming {
                        KeyStrip(
                            router: router, ime: panel == .keyboard, haptics: controller.settings.keyHaptics,
                            ready: state.connected, toast: model.journal.toast) { open(.none) }
                    }
                }
            }
            if streaming {
                // 两种状态共用这一处，面板的滚动位置才不会丢
                if state.connected ? !typing : panel == .quality {
                    SessionOverlay(controller: controller, files: model.files, state: state, router: router, panel: panel, split: split, open: open)
                }
                if state.phase == .recovering {
                    Label(state.message, systemImage: "hourglass").font(.subheadline)
                        .padding(.horizontal, 18).padding(.vertical, 12).glassEffect(.regular, in: .capsule)
                        .accessibilityIdentifier("recovering")
                        // 面板在竖屏占下半边，提示让到上面
                        .frame(maxHeight: .infinity, alignment: panel == .quality ? .top : .center).padding(.vertical, 24)
                }
            } else {
                ConnectionPage(controller: controller, state: state)
            }
        }
        .environment(\.colorScheme, .dark)
        .defersSystemGestures(on: controller.presented ? .all : [])
        .onChange(of: state.id) { open(.none) }
        .onChange(of: state.phase) {
            // 短暂重建画面时留着键盘。改分辨率、编码时也会重建，画质面板由用户自己收起。新会话和结束会话都收起。
            if !state.connected, !(state.phase == .recovering && (typing || panel == .quality)) { open(.none) }
            #if DEBUG
            if state.connected, let panel = DebugLaunch.panel { open(panel) }
            #endif
        }
        .onChange(of: controller.presented) { if !controller.presented { open(.none) } }
    }

    private struct Layout: Equatable {
        let size: CGSize
        let video: CGSize
        let minimum: CGFloat
    }

    private var stage: some View {
        GeometryReader { geometry in
            // 横屏键盘只缩小可视高度，保持文字大小，把指针周围的区域移到键盘上面
            let minimum = typing && !split ? min(window.width, window.height * state.size.width / state.size.height) : 0
            ZStack {
                StageView(
                    router: router, output: controller.output, cursor: state.cursor,
                    showsCursor: state.connected && state.cursorVisible
                        && (state.mode == .pad || (state.mode == .direct && router.pointing)))
                PadView(
                    router: router, settings: controller.settings, mode: state.mode,
                    controlling: state.connected && controller.presented && !model.files.presented && [.none, .toolbar, .keys, .keyboard].contains(panel),
                    wantsKeys: panel != .keyboard
                ) { ring = Ring(point: $0) }
                if let ring { ClickRing().position(ring.point).id(ring.id).allowsHitTesting(false) }
                if state.connected, state.preset.hud != .hidden, panel == .none || panel == .toolbar {
                    HudView(state: state, controller: controller) { open(.quality) }
                        .padding(split ? 8 : 24)
                }
            }
            .onChange(of: Layout(size: geometry.size, video: state.size, minimum: minimum), initial: true) { _, layout in
                guard layout.size.width > 0, layout.size.height > 0 else { return }
                var next = router.view
                next.screen = layout.size
                next.video = layout.video
                next.minimumWidth = layout.minimum
                next.pixels = UITraitCollection.current.displayScale
                next = next.bounded()
                router.view = layout.minimum > 0 ? next.focus(router.x, router.y) : next.reveal(router.x, router.y)
            }
        }
        .clipped()
    }

    private var pad: some View {
        VStack(spacing: 10) {
            HStack(spacing: 8) {
                Button(state.mode.title, systemImage: state.mode.symbol) { open(.mode) }.buttonStyle(.glassProminent).disabled(!state.connected)
                Group {
                    Button("键盘") { open(.keyboard) }.accessibilityIdentifier("pad-keyboard")
                    Button("按键") { open(.keys) }
                }
                .disabled(!state.connected || state.mode == .watch)
                Spacer(minLength: 0)
                Button("旋转", systemImage: "rotate.right") { Orientation.lock(.landscape) }.labelStyle(.iconOnly)
            }
            .buttonStyle(.glass).font(.subheadline.weight(.semibold))
            ZStack {
                VStack(spacing: 7) {
                    Accent()
                    Text(state.mode == .watch ? "仅观看" : "单手触控板").font(.headline).foregroundStyle(.secondary)
                    Text(state.mode != .watch ? "单指移动 · 双指滚动 · 双指轻点右键"
                        : controller.settings.pinchZoom ? "双指捏合缩放画面" : "已关闭双指缩放").font(.caption).foregroundStyle(.tertiary)
                }
                if state.connected {
                    PadView(router: router, settings: controller.settings, mode: state.mode, padOnly: true,
                            controlling: controller.presented && panel == .none, wantsKeys: false)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .glassEffect(.regular, in: .rect(cornerRadius: 26))
            if state.connected, state.mode != .watch {
                HStack(spacing: 8) {
                    MouseButton(title: "左键", button: 0, router: router, haptics: controller.settings.keyHaptics)
                    MouseButton(title: "中键", button: 2, router: router, haptics: controller.settings.keyHaptics).frame(maxWidth: 80)
                    MouseButton(title: "右键", button: 1, router: router, haptics: controller.settings.keyHaptics)
                }
                .frame(height: 52)
            }
        }
        .padding(12)
    }
}

/// 按住期间一直按着远端的鼠标键，可以配合触控板拖动。
private struct MouseButton: View {
    let title: String
    let button: Int
    let router: InputRouter
    let haptics: Bool
    @State private var held = false
    @GestureState private var touching = false

    var body: some View {
        Text(title).font(.subheadline.weight(.semibold))
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .glassEffect(.regular.tint(held ? .accentColor : nil).interactive(), in: .rect(cornerRadius: 18))
            .contentShape(.rect)
            .gesture(DragGesture(minimumDistance: 0).updating($touching) { _, state, _ in state = true })
            .onChange(of: touching) { _, down in press(down) }
            .onDisappear { press(false) }
            .sensoryFeedback(.impact, trigger: held) { _, down in down && haptics }
            .accessibilityAddTraits(.isButton)
            .accessibilityAction { router.click(button) }
    }

    private func press(_ down: Bool) {
        guard held != down else { return }
        held = down
        router.button(button, down)
    }
}

/// 直触右键时的落点提示。
private struct ClickRing: View {
    @State private var grown = false

    var body: some View {
        ZStack {
            Circle().stroke(Color.brandCyan, lineWidth: 2).frame(width: 26, height: 26)
            Circle().stroke(Color.brandViolet, lineWidth: 2).frame(width: 38, height: 38)
        }
        .scaleEffect(grown ? 1.7 : 0.8).opacity(grown ? 0 : 1)
        .onAppear { withAnimation(.easeOut(duration: 0.35)) { grown = true } }
    }
}

struct ConnectionPage: View {
    @Environment(AppModel.self) private var model
    let controller: SessionController
    let state: SessionState

    var body: some View {
        ScrollView {
            VStack(spacing: 18) {
                PixelLogo(size: 44)
                Text(title).font(.title3.bold()).multilineTextAlignment(.center)
                    .foregroundStyle(state.terminal ? Color.danger : .primary)
                if !state.terminal {
                    Steps(titles: ["联系对方", "交换地址", "打洞直连", "建立画面"], step: state.step)
                    if state.target.manual { Note(text: "手动 IP 连接，请确认远端电脑身份。", color: .warning, symbol: "exclamationmark.shield") }
                }
                Note(text: state.message, color: state.terminal ? .danger : .secondary).accessibilityIdentifier("connection-message")
                if state.phase == .failed {
                    HStack {
                        Button { controller.retry() } label: { Label("重试", systemImage: "arrow.clockwise").frame(maxWidth: .infinity) }
                            .buttonStyle(.glassProminent)
                        Button {
                            model.page = .diagnostics
                            controller.disconnect()
                        } label: { Label("网络诊断", systemImage: "waveform.path.ecg").frame(maxWidth: .infinity) }
                            .buttonStyle(.glass)
                    }
                    Button("复制诊断信息") { model.journal.copy("第 \(state.step + 1) 阶段 · \(state.message)") }.font(.footnote)
                }
                Button { controller.disconnect() } label: { Text(state.terminal ? "关闭" : "取消").frame(maxWidth: .infinity) }
                    .buttonStyle(.glass)
            }
            .controlSize(.large).padding(24).frame(maxWidth: 440)
            .glassEffect(.regular, in: .rect(cornerRadius: 32))
            .padding(18).frame(maxWidth: .infinity)
        }
        .scrollBounceBehavior(.basedOnSize)
        .defaultScrollAnchor(.center)
        .background {
            // 玻璃需要有内容可以折射
            ZStack {
                Color(uiColor: UIColor(hex: 0x0F1117))
                Circle().fill(Color.brandCyan.opacity(0.35)).frame(width: 320).blur(radius: 90).offset(x: -140, y: -160)
                Circle().fill(Color.brandViolet.opacity(0.4)).frame(width: 360).blur(radius: 100).offset(x: 150, y: 170)
            }
            .ignoresSafeArea()
        }
    }

    private var title: String {
        state.terminal ? state.phase.title : state.retry > 0 ? "正在重新连接 · \(state.retry) / 3" : "正在连接 \(state.target.name)"
    }
}
