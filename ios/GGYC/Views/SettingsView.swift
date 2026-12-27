import SwiftUI

struct SettingsView: View {
    @Environment(AppModel.self) private var model
    @State private var update = ""
    @State private var checking = false
    private static let repo = URL(string: "https://github.com/MarushiruDonato/GGYC")!

    private func bind<T>(_ key: WritableKeyPath<Settings, T>) -> Binding<T> {
        Binding { model.settings[keyPath: key] } set: {
            var next = model.settings
            next[keyPath: key] = $0
            model.save(next)
        }
    }

    var body: some View {
        let s = model.settings
        NavigationStack {
            Form {
                Section {
                    HStack(spacing: 12) {
                        PixelLogo(size: 42)
                        VStack(alignment: .leading, spacing: 3) {
                            Text(s.name).font(.headline)
                            Text("本机 · 主控端 · \(model.selfId.shortId)").font(.caption.monospaced()).foregroundStyle(.secondary)
                        }
                        Spacer()
                        Button("修改本机名称", systemImage: "pencil") { model.renaming = Device(id: model.selfId, name: s.name) }
                            .labelStyle(.iconOnly).buttonStyle(.bordered).buttonBorderShape(.circle)
                    }
                    Button("配对新设备", systemImage: "plus") { model.showPair() }
                }
                Section {
                    Picking("默认触控模式", bind(\.mode), in: [.pad, .direct])
                    VStack(alignment: .leading) {
                        LabeledContent("指针灵敏度") { Text(Optional(s.sensitivity).metric("×")).monospacedDigit() }
                        Slider(value: bind(\.sensitivity), in: 0.5...3, step: 0.1) { Text("指针灵敏度") }
                    }
                    Toggle("自然滚动", isOn: bind(\.natural))
                    Toggle("双指缩放", isOn: bind(\.pinchZoom))
                    if UIDevice.current.userInterfaceIdiom == .phone {
                        Toggle("虚拟按键振动反馈", isOn: bind(\.keyHaptics))
                        Toggle("长按振动反馈", isOn: bind(\.vibrate))
                    }
                    Toggle("外接键鼠直通", isOn: bind(\.hardwareInput))
                    Picking("把手停靠边", bind(\.dock))
                } header: { Text("操控与手势") } footer: {
                    Text(s.pinchZoom ? "双指同向滑动可滚动页面，张开或合拢可缩放。放大后双指按住再拖动可平移（直触时直接拖动），三指双击复原。"
                        : "远程控制时双指滑动只滚动页面。关闭缩放后，画面恢复到原来的比例。")
                }
                Section("画面与声音") {
                    NavigationLink {
                        Form { PresetForm(preset: model.settings.preset) { bind(\.preset).wrappedValue = $0 } }
                            .navigationTitle("默认预设").navigationBarTitleDisplayMode(.inline)
                    } label: {
                        VStack(alignment: .leading, spacing: 3) {
                            Text("默认预设")
                            Text(s.preset.label).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    Picking("全屏缩放", bind(\.scale))
                    Picking("默认性能角标", bind(\.preset.hud))
                    Toggle("会话中保持常亮", isOn: bind(\.stayAwake))
                    Toggle("切到其他应用时自动画中画", isOn: bind(\.autoPip))
                }
                Section { NetworkSimPanel(model.session) }
                Section {
                    Picking(title: "无操作自动断开", values: [0, 5, 15, 30, 60], value: bind(\.idleMinutes)) { $0 == 0 ? "关闭" : "\($0) 分" }
                    ForEach(model.devices) { device in
                        LabeledContent(device.name) {
                            Button("移除", role: .destructive) { model.unpairing = device }.buttonStyle(.borderless)
                        }
                    }
                } header: { Text("安全与信任") } footer: {
                    Text("离开会话、进入画中画或收起键盘会自动释放所有按键。")
                }
                Section("关于与日志") {
                    Button { Task { await check() } } label: {
                        LabeledContent("检查更新") { Text(checking ? "正在检查…" : update.isEmpty ? "v\(Journal.version)" : update) }
                    }
                    ShareLink("分享本次诊断日志", item: model.journal.exportText)
                    Link(destination: Self.repo.appending(path: "blob/master/LICENSE")) {
                        LabeledContent("开源许可", value: "GPL-3.0-or-later")
                    }
                    Link("项目源码", destination: Self.repo)
                }
                .foregroundStyle(.primary)
            }
            .navigationTitle("设置")
        }
    }

    /// iOS 版随项目发布页更新，不能在应用里直接安装，只比较版本号。
    private func check() async {
        guard !checking else { return }
        checking = true
        defer { checking = false }
        do {
            var request = URLRequest(url: URL(string: "https://api.github.com/repos/MarushiruDonato/GGYC/releases/latest")!)
            request.timeoutInterval = 8
            let latest = JSON(text: String(decoding: try await URLSession.shared.data(for: request).0, as: UTF8.self)).text("tag_name")
            update = latest.isEmpty ? "暂未发布" : latest == "v\(Journal.version)" ? "已是最新版本" : "最新版本 \(latest)"
        } catch {
            update = "检查失败"
        }
    }
}
