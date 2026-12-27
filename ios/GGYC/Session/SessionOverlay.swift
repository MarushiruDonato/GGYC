import SwiftUI

/// 会话中的悬浮控件：边缘把手展开成工具栏，再从工具栏打开各个面板。
struct SessionOverlay: View {
    let controller: SessionController
    let files: FilesController
    let state: SessionState
    let router: InputRouter
    let panel: SessionPanel
    let split: Bool
    let open: (SessionPanel) -> Void
    @Namespace private var glass
    @State private var hiddenWarning: Int64?

    private var controls: Bool { state.mode != .watch }
    private var monitors: [JSON] { state.hud?.objects("monitors") ?? [] }
    private var active: Preset { state.preset.negotiated(state.hud) }

    private func edit(_ key: (inout Preset) -> Void) {
        var next = state.preset
        key(&next)
        controller.change(next)
    }

    var body: some View {
        ZStack {
            if panel != .none {
                Color.black.opacity(panel == .toolbar ? 0.001 : 0.25).ignoresSafeArea()
                    .onTapGesture { open(.none) }.accessibilityLabel("收起").accessibilityAddTraits(.isButton)
            }
            GlassEffectContainer(spacing: 20) {
                ZStack {
                    if panel == .none { EdgeHandle(controller: controller, glass: glass) { open(.toolbar) } }
                    if panel == .toolbar { toolbar.frame(maxHeight: .infinity, alignment: .top).padding(.top, split ? 4 : 10) }
                }
            }
            if panel == .none || panel == .toolbar {
                notices.frame(maxHeight: .infinity, alignment: .top).padding(.top, panel == .toolbar ? 74 : 10)
            }
            switch panel {
            case .quality: quality
            case .mode: card { modes }
            case .monitors: card { screens }
            case .disconnect: card { disconnect }
            default: EmptyView()
            }
        }
    }

    // MARK: 工具栏

    private var toolbar: some View {
        HStack(spacing: 2) {
            ScrollView(.horizontal) {
                HStack(spacing: 2) {
                    tool(state.mode.title, state.mode.symbol, "tool-mode") { open(.mode) }
                    if controls {
                        tool("键盘", "keyboard", "tool-keyboard") { open(.keyboard) }
                        tool("特殊按键", "command", "tool-keys") { open(.keys) }
                    }
                    if monitors.count > 1 { tool("切换显示器", "rectangle.on.rectangle", "tool-monitors") { open(.monitors) } }
                    tool("远程声音", state.preset.audio ? "speaker.wave.2" : "speaker.slash", "tool-audio") { edit { $0.audio.toggle() } }
                    tool("画质", "slider.horizontal.3", "tool-quality") { open(.quality) }
                    if state.files, let id = state.target.device {
                        tool("文件传输", "folder", "tool-files") {
                            open(.none)
                            files.open(Device(id: id, name: state.target.name))
                        }
                    }
                    tool("性能角标 · \(state.preset.hud.title)", "gauge.with.needle", "tool-hud") { edit { $0.hud = $0.hud.next } }
                    if controller.pip?.possible == true { tool("画中画", "pip.enter", "tool-pip") { controller.togglePip() } }
                    if UIDevice.current.userInterfaceIdiom == .phone {
                        tool(split ? "切换到横屏" : "切换到竖屏", "rotate.right", "tool-rotate") {
                            open(.none)
                            Orientation.lock(split ? .landscape : .portrait)
                        }
                    }
                }
            }
            .scrollIndicators(.hidden).scrollBounceBehavior(.basedOnSize, axes: .horizontal)
            .fixedSize(horizontal: !split, vertical: true)
            Button("断开", systemImage: "xmark") { open(.disconnect) }
                .labelStyle(.iconOnly).font(.body.weight(.bold)).foregroundStyle(.white)
                .frame(width: 44, height: 44).background(Color(uiColor: UIColor(hex: 0xE11D48)), in: .circle)
                .accessibilityIdentifier("tool-disconnect")
        }
        .padding(6)
        .glassEffect(.regular.interactive(), in: .capsule)
        .glassEffectID("handle", in: glass)
        .padding(.horizontal, 10)
    }

    private func tool(_ title: String, _ symbol: String, _ id: String, action: @escaping () -> Void) -> some View {
        Button(title, systemImage: symbol, action: action)
            .labelStyle(.iconOnly).font(.title3).foregroundStyle(.white)
            .frame(width: 46, height: 44).contentShape(.rect)
            .buttonStyle(.plain).accessibilityIdentifier(id)
    }

    @ViewBuilder private var notices: some View {
        VStack(spacing: 6) {
            if !state.warning.isEmpty, hiddenWarning != state.id || panel == .toolbar {
                notice(state.warning) { hiddenWarning = state.id }
            }
            if state.hud?.bool("limited") == true, controller.showBandwidthHint, let lower = active.lower {
                HStack(spacing: 0) {
                    Button("带宽紧张，降到 \(lower.height.resolution) \(lower.fps) fps") {
                        controller.change(state.preset.applying(shown: active, edited: lower))
                        controller.dismissBandwidthHint()
                    }
                    .padding(.leading, 14)
                    close { controller.dismissBandwidthHint() }
                }
                .font(.caption.weight(.semibold)).foregroundStyle(Color.warning).glassEffect(.regular, in: .capsule)
            }
        }
        .padding(.horizontal, 50)
    }

    private func notice(_ text: String, hide: @escaping () -> Void) -> some View {
        HStack(spacing: 0) {
            Text(text).lineLimit(3).fixedSize(horizontal: false, vertical: true).padding(.leading, 14).padding(.vertical, 8)
            close(hide)
        }
        .font(.caption).foregroundStyle(Color.warning).glassEffect(.regular, in: .rect(cornerRadius: 18))
    }

    private func close(_ action: @escaping () -> Void) -> some View {
        Button("收起提示", systemImage: "xmark", action: action).labelStyle(.iconOnly).frame(width: 40, height: 36)
    }

    // MARK: 面板

    private func card(@ViewBuilder _ content: () -> some View) -> some View {
        VStack(alignment: .leading, spacing: 14, content: content)
            .padding(20).frame(maxWidth: 380)
            .glassEffect(.panel, in: .rect(cornerRadius: 28))
            .padding(18)
            .transition(.scale(scale: 0.94).combined(with: .opacity))
    }

    @ViewBuilder private var modes: some View {
        Text("操控模式").font(.headline)
        Picker("操控模式", selection: Binding { state.mode } set: {
            controller.setMode($0)
            open(.none)
        }) { ForEach(ControlMode.allCases, id: \.self) { Text($0.title).tag($0) } }
            .pickerStyle(.segmented)
        Text(state.mode == .direct
            ? "像平板一样操作：轻点单击，单指滑动滚动页面，长按松手为右键，长按后拖动可拖拽或选中文字。双指捏合缩放，放大后双指滑动平移。"
            : "单指连点两下打开，第二下按住移动可拖拽，松手放下。双指轻点为右键，双指上下或左右滑动可滚动。")
            .font(.footnote).foregroundStyle(.white.opacity(0.8))
    }

    @ViewBuilder private var screens: some View {
        Text("选择显示器").font(.headline)
        let current = state.hud?.int("monitor", -1) ?? -1
        ScrollView(.horizontal) {
            HStack(spacing: 12) {
                ForEach(monitors, id: \.monitorIndex) { monitor in
                    let index = monitor.monitorIndex
                    let selected = current == -1 ? monitor.bool("is_primary") : current == index
                    Button {
                        controller.setMonitor(index)
                        open(.none)
                    } label: {
                        VStack(spacing: 5) {
                            Image(systemName: "display").font(.largeTitle).overlay { Text("\(index + 1)").font(.caption.bold()).offset(y: -4) }
                            Text(verbatim: "\(monitor.int("width"))×\(monitor.int("height"))").font(.caption2.monospacedDigit())
                        }
                        .foregroundStyle(selected ? Color.brandCyan : .white).padding(8)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("显示器 \(index + 1)").accessibilityAddTraits(selected ? .isSelected : [])
                }
            }
        }
        .scrollIndicators(.hidden)
    }

    @ViewBuilder private var disconnect: some View {
        Text("断开远程会话？").font(.headline)
        Text(state.target.name).foregroundStyle(.secondary)
        HStack {
            Button { open(.none) } label: { Text("取消").frame(maxWidth: .infinity) }.buttonStyle(.glass)
            Button { controller.disconnect() } label: { Text("断开").frame(maxWidth: .infinity) }
                .buttonStyle(.glassProminent).tint(.red).accessibilityIdentifier("confirm-disconnect")
        }
        .controlSize(.large)
    }

    private var quality: some View {
        let offered = state.hud?.strings("codecs") ?? []
        let codecs = VideoCodec.allCases.filter { $0 != .auto && (offered.isEmpty || offered.contains($0.rawValue)) }
        return ScrollView {
            VStack(alignment: .leading, spacing: 13) {
                HStack {
                    Text("画质与会话控制").font(.headline)
                    Spacer()
                    Button("收起画质", systemImage: "xmark") { open(.none) }.labelStyle(.iconOnly).buttonStyle(.glass).buttonBorderShape(.circle)
                }
                PresetForm(preset: active, codecs: codecs) {
                    controller.change(state.preset.applying(shown: active, edited: $0, picked: true), picked: true)
                } change: {
                    controller.change(state.preset.applying(shown: active, edited: $0))
                }
                Picking("画面缩放", Binding { router.view.mode } set: { router.view = router.view.resetZoom($0) })
                Picking("性能角标", Binding { state.preset.hud } set: { value in edit { $0.hud = value } })
                NetworkSimPanel(controller)
                if controls {
                    Button { router.release() } label: { Label("释放全部按键", systemImage: "arrow.counterclockwise").frame(maxWidth: .infinity) }
                        .buttonStyle(.glass)
                }
            }
            .font(.subheadline).padding(18)
        }
        .frame(maxWidth: split ? .infinity : 350, maxHeight: split ? 560 : .infinity)
        .glassEffect(.panel, in: .rect(cornerRadius: 30))
        .padding(10)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: split ? .bottom : .trailing)
        .transition(.move(edge: split ? .bottom : .trailing).combined(with: .opacity))
        .accessibilityIdentifier("quality-panel")
    }
}

private extension Glass {
    /// 有大段文字的面板垫暗一些，压在鲜艳的画面上也看得清。
    static var panel: Glass { .regular.tint(.black.opacity(0.55)) }
}

private extension JSON {
    var monitorIndex: Int { int("index") }
}

/// 停在屏幕边缘的小把手，可以拖到别的边。一会儿不碰就变淡。
private struct EdgeHandle: View {
    let controller: SessionController
    let glass: Namespace.ID
    let show: () -> Void
    @State private var dim = false
    @State private var touched = 0
    @State private var drag: CGPoint?

    var body: some View {
        GeometryReader { geometry in
            let size = geometry.size, top = controller.handle.dock == .top
            Button(action: show) {
                Capsule().fill(LinearGradient(colors: [.brandCyan, .brandViolet], startPoint: top ? .leading : .top, endPoint: top ? .trailing : .bottom))
                    .frame(width: top ? 24 : 4, height: top ? 4 : 24)
                    .frame(width: top ? 54 : 20, height: top ? 20 : 54)
                    .glassEffect(.regular.interactive(), in: .capsule)
                    .glassEffectID("handle", in: glass)
                    .frame(width: 48, height: 48, alignment: top ? .top : controller.handle.dock == .left ? .leading : .trailing)
                    .contentShape(.rect)
            }
            .buttonStyle(.plain)
            .opacity(dim ? 0.45 : 1)
            .position(drag ?? rest(size))
            .highPriorityGesture(DragGesture(minimumDistance: 8, coordinateSpace: .named("handle")).onChanged {
                touched += 1
                drag = $0.location
            }.onEnded { value in
                let x = min(size.width, max(0, value.location.x)), y = min(size.height, max(0, value.location.y))
                let dock: Dock = y < min(x, size.width - x) ? .top : x < size.width / 2 ? .left : .right
                withAnimation(.snappy) {
                    controller.handle = HandlePosition(dock: dock, fraction: dock == .top ? x / size.width : y / size.height)
                    drag = nil
                }
            })
            .accessibilityLabel("会话工具栏").accessibilityIdentifier("handle")
        }
        .coordinateSpace(.named("handle"))
        .task(id: touched) {
            withAnimation { dim = false }
            try? await Task.sleep(for: .seconds(3))
            if !Task.isCancelled { withAnimation(.easeOut(duration: 0.6)) { dim = true } }
        }
    }

    private func rest(_ size: CGSize) -> CGPoint {
        let along = controller.handle.fraction
        func clamp(_ value: CGFloat, _ length: CGFloat) -> CGFloat { min(max(24, length - 24), max(24, value)) }
        return switch controller.handle.dock {
        case .top: CGPoint(x: clamp(size.width * along, size.width), y: 26)
        case .left: CGPoint(x: 26, y: clamp(size.height * along, size.height))
        case .right: CGPoint(x: size.width - 26, y: clamp(size.height * along, size.height))
        }
    }
}
