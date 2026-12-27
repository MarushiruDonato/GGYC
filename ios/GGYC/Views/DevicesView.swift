import SwiftUI

struct DevicesView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        @Bindable var model = model
        NavigationSplitView {
            list(selection: $model.selected)
        } detail: {
            if let device = model.devices.first(where: { $0.id == model.selected }) {
                DeviceDetail(device: device).id(device.id)
            } else {
                ContentUnavailableView("选择一台设备", systemImage: "desktopcomputer", description: Text("查看线路、连接预设和测速。"))
            }
        }
        .navigationSplitViewStyle(.balanced)
        .onChange(of: model.selected) { model.checkPresence() }
    }

    private func list(selection: Binding<String?>) -> some View {
        let devices = model.devices.sorted {
            (model.presence($0.id).group.rawValue, $0.name) < (model.presence($1.id).group.rawValue, $1.name)
        }
        return List(selection: selection) {
            SessionSection()
            if !devices.isEmpty {
                Section("已配对设备 · \(devices.count { model.presence($0.id).group.reachable }) 台在线") {
                    ForEach(devices) { device in
                        DeviceRow(device: device).tag(device.id)
                            .swipeActions {
                                Button("取消配对", systemImage: "trash") { model.unpairing = device }.tint(.red)
                                Button("改名", systemImage: "pencil") { model.renaming = device }.tint(.gray)
                            }
                    }
                }
            }
        }
        .overlay {
            if devices.isEmpty, model.session.state == nil {
                ContentUnavailableView {
                    Label("还没有配对的电脑", systemImage: "desktopcomputer")
                } description: {
                    Text("在电脑上打开 GG远程，选择「添加设备」。")
                } actions: {
                    Button("添加第一台设备") { model.showPair() }.buttonStyle(.glassProminent)
                    Button("在局域网中查找") {
                        model.temporary = false
                        model.page = .connect
                    }
                }
            }
        }
        .refreshable { await model.refresh() }
        .navigationTitle("GG远程")
        .toolbar {
            ToolbarItem(placement: .topBarLeading) { PixelLogo(size: 26) }.sharedBackgroundVisibility(.hidden)
            ToolbarItem(placement: .primaryAction) {
                Button("配对新设备", systemImage: "plus") { model.showPair() }
            }
        }
    }
}

struct DeviceRow: View {
    @Environment(AppModel.self) private var model
    let device: Device

    var body: some View {
        let presence = model.presence(device.id), link = model.link(device.id)
        HStack(spacing: 12) {
            Image(systemName: device.controllerOnly ? "iphone" : device.platform == .macos ? "macbook" : "desktopcomputer")
                .font(.title3).frame(width: 30)
                .foregroundStyle(presence.group.reachable ? .primary : .secondary)
            VStack(alignment: .leading, spacing: 3) {
                Text(device.name).font(.headline).lineLimit(1)
                HStack(spacing: 5) {
                    Circle().fill(presence.group.color).frame(width: 7, height: 7)
                    Text(presence.label).foregroundStyle(presence.group.color)
                    if let platform = device.platform { Text(platform.label).foregroundStyle(.secondary) }
                    if let rtt = link?.rtt, presence.group.reachable {
                        Text("上次 \(Optional(rtt).metric(" ms", digits: 0))").foregroundStyle(.secondary).monospacedDigit()
                    }
                }
                .font(.caption).lineLimit(1)
            }
            Spacer(minLength: 0)
            if !device.controllerOnly {
                Button("远程控制 \(device.name)", systemImage: "cursorarrow") {
                    model.connect(Target(name: device.name, kind: .device(device.id)))
                }
                .labelStyle(.iconOnly).buttonStyle(.borderedProminent).buttonBorderShape(.circle)
            }
        }
        .padding(.vertical, 4)
    }
}

/// 正在进行、但没有铺满屏幕的会话。
struct SessionSection: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        if let state = model.session.state {
            Section("当前会话") {
                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        Text(state.target.name).font(.headline)
                        Spacer()
                        Tag(text: model.session.pipActive ? "画中画" : state.phase.title, color: state.terminal ? .danger : .accentColor)
                    }
                    Text(summary(state)).font(.caption).foregroundStyle(.secondary)
                    HStack {
                        Button(state.terminal ? "关闭" : "断开连接", role: .destructive) { model.session.disconnect() }
                            .buttonStyle(.bordered)
                        Spacer()
                        Button(state.terminal ? "查看详情" : "返回会话") { model.session.present() }
                            .buttonStyle(.borderedProminent)
                    }
                }
                .padding(.vertical, 4)
            }
        }
    }

    private func summary(_ state: SessionState) -> String {
        guard let hud = state.hud else { return state.message }
        return [state.route, hud.text("label"), hud.int("time").durationText].filter { !$0.isEmpty }.joined(separator: " · ")
    }
}

struct DeviceDetail: View {
    @Environment(AppModel.self) private var model
    let device: Device

    var body: some View {
        let presence = model.presence(device.id), link = model.link(device.id)
        let target = Target(name: device.name, kind: .device(device.id))
        Form {
            Section {
                HStack {
                    Tag(text: presence.label, color: presence.group.color)
                    if let platform = device.platform { Text(platform.label).foregroundStyle(.secondary) }
                    Spacer()
                    Button {
                        model.journal.copy(device.id)
                    } label: {
                        Label(device.id.shortId, systemImage: "doc.on.doc").font(.footnote.monospaced())
                    }
                    .buttonStyle(.borderless).accessibilityLabel("复制设备 ID")
                }
                if let detail = presence.detail {
                    Note(text: detail, color: presence.pairingNotice == nil ? .secondary : .warning)
                }
                if presence.pairingNotice != nil {
                    Button("重新配对", systemImage: "plus") { model.showPair() }
                }
            }
            if device.controllerOnly {
                Section { Text("这台设备只能用来控制电脑，不能被连接。").foregroundStyle(.secondary) }
            } else {
                Section {
                    Button { model.connect(target) } label: {
                        Label("远程控制", systemImage: "cursorarrow").frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.glassProminent).controlSize(.large)
                    HStack {
                        Button { model.connect(target, watch: true) } label: {
                            Label("仅观看", systemImage: "eye").frame(maxWidth: .infinity)
                        }
                        Button { model.startTest(device) } label: {
                            Label("测速", systemImage: "gauge.with.needle").frame(maxWidth: .infinity)
                        }
                    }
                    .buttonStyle(.glass).controlSize(.large)
                    if device.files {
                        Button { model.files.open(device) } label: { Label("文件传输", systemImage: "folder").frame(maxWidth: .infinity) }
                            .buttonStyle(.glass).controlSize(.large).accessibilityIdentifier("open-files")
                    }
                }
                .listRowInsets(EdgeInsets(top: 5, leading: 0, bottom: 5, trailing: 0))
                .listRowBackground(Color.clear).listRowSeparator(.hidden)
                Section("上次连接") {
                    LabeledContent("线路") {
                        HStack {
                            Text(link.map { "\($0.route) · \($0.rtt.metric(" ms"))" } ?? "尚未连接")
                            Signal(rtt: link?.rtt)
                        }
                    }
                    LabeledContent("连接方式", value: method(link))
                }
                Section("连接预设") {
                    PresetForm(preset: model.preset(device.id)) { model.savePreset(device.id, $0) }
                }
            }
        }
        .navigationTitle(device.name).navigationBarTitleDisplayMode(.inline)
        .toolbar {
            Menu("更多", systemImage: "ellipsis") {
                Button("修改设备名", systemImage: "pencil") { model.renaming = device }
                Button("取消配对", systemImage: "trash", role: .destructive) { model.unpairing = device }
            }
        }
    }

    private func method(_ link: LastLink?) -> String {
        guard let link else { return "—" }
        return link.route == "局域网" ? "直连 · 无需打洞" : link.rounds > 0 ? "直连 · 第 \(link.rounds) 轮" : link.route
    }
}
