import SwiftUI

struct ConnectView: View {
    @Environment(AppModel.self) private var model
    @State private var addr = ""
    @State private var code = ""
    @State private var watch = false
    @State private var chosen: Host?

    var body: some View {
        @Bindable var model = model
        NavigationStack {
            Form {
                Section {
                    Picker("连接方式", selection: $model.temporary) {
                        Text("局域网").tag(false)
                        Text("临时连接").tag(true)
                    }
                    .pickerStyle(.segmented)
                    .listRowBackground(Color.clear).listRowInsets(EdgeInsets())
                }
                SessionSection()
                if model.temporary { temporary } else { nearby; manual }
                Section("默认连接预设") {
                    Button { model.page = .settings } label: {
                        LabeledContent { Image(systemName: "chevron.right").font(.footnote) } label: {
                            Text(model.settings.preset.label).foregroundStyle(.primary)
                        }
                    }
                }
            }
            .refreshable { await model.discover() }
            .navigationTitle("连接与协助")
            .toolbar {
                if !model.temporary {
                    if model.scanning { ProgressView() } else {
                        Button("刷新局域网", systemImage: "arrow.clockwise") { Task { await model.discover() } }
                    }
                }
            }
            .task(id: "\(model.temporary)\(model.selfId)\(model.journal.generation)") {
                if !model.temporary { await model.discover() }
            }
            .confirmationDialog(chosen?.name ?? "", isPresented: Binding { chosen != nil } set: { if !$0 { chosen = nil } },
                                titleVisibility: .visible, presenting: chosen) { host in
                Button("远程控制") { connect(host) }
                Button("仅观看") { connect(host, watch: true) }
            } message: { Text("\($0.addr) · \($0.id.shortId)") }
        }
    }

    private func connect(_ host: Host, watch: Bool = false) {
        model.connect(Target(name: host.name, kind: .lan(addr: host.addr, expected: host.id)), watch: watch)
    }

    private var nearby: some View {
        Section {
            if model.hosts.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text(model.scanning ? "正在查找电脑…" : "暂未发现电脑").font(.headline)
                    Text("请连接同一局域网，并在电脑上开启「允许被控」。").font(.footnote).foregroundStyle(.secondary)
                }
                .padding(.vertical, 4)
            }
            ForEach(model.hosts) { host in
                HStack {
                    Button { chosen = host } label: {
                        VStack(alignment: .leading, spacing: 3) {
                            Text(host.name).font(.headline).foregroundStyle(.primary)
                            Text([host.platform?.label, host.addr.replacing(":50680", with: "")].compactMap(\.self).joined(separator: " · "))
                                .font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading).contentShape(.rect)
                    }
                    .buttonStyle(.plain)
                    if model.devices.contains(where: { $0.id == host.id }) {
                        let presence = model.presence(host.id)
                        Tag(text: presence.pairingNotice == nil ? "已配对" : presence.label,
                            color: presence.pairingNotice == nil ? .success : .warning)
                    }
                    Button("连接 \(host.name)", systemImage: "cursorarrow") { connect(host) }
                        .labelStyle(.iconOnly).buttonStyle(.borderedProminent).buttonBorderShape(.circle)
                }
            }
        } header: {
            Text(model.hosts.isEmpty ? "附近的电脑" : "附近的电脑 · \(model.hosts.count)")
        } footer: {
            if !model.scanError.isEmpty {
                Text(model.scanError).foregroundStyle(Color.danger)
            } else if model.hosts.isEmpty, !model.scanning {
                Text("一直找不到时，请在「设置 › 隐私与安全性 › 本地网络」里允许 GG远程。")
            }
        }
    }

    private var manual: some View {
        Section {
            TextField("192.168.1.10 或 [IPv6]:50680", text: $addr)
                .font(.body.monospaced()).keyboardType(.asciiCapable)
                .textInputAutocapitalization(.never).autocorrectionDisabled()
                .submitLabel(.go).onSubmit { dial() }
                .accessibilityIdentifier("manual-address")
            HStack {
                Button { dial() } label: { Label("远程控制", systemImage: "cursorarrow").frame(maxWidth: .infinity) }
                    .buttonStyle(.borderedProminent).accessibilityIdentifier("manual-connect")
                Button { dial(watch: true) } label: { Label("仅观看", systemImage: "eye").frame(maxWidth: .infinity) }
                    .buttonStyle(.bordered)
            }
            .disabled(address.isEmpty)
        } header: {
            Text("手动输入 IP")
        } footer: {
            Text("默认端口 50680。手填地址无法事先核对设备 ID，连接前请确认电脑身份。")
        }
    }

    private var address: String { addr.trimmingCharacters(in: .whitespaces) }

    private func dial(watch: Bool = false) {
        if !address.isEmpty { model.connect(Target(name: address, kind: .lan(addr: address, expected: nil)), watch: watch) }
    }

    private var temporary: some View {
        Section {
            CodeField(code: $code)
            PasteButton(payloadType: String.self) { values in
                if let value = values.first.flatMap(normalizeCode), value.count == 8 { code = value }
                else { model.journal.toast("剪贴板里没有有效的 8 位短码") }
            }
            Toggle("仅观看", isOn: $watch)
            Button {
                model.connect(Target(name: "临时连接", kind: .code(normalizeCode(code) ?? "")), watch: watch)
                code = ""
            } label: { Label("发起临时连接", systemImage: "ticket").frame(maxWidth: .infinity) }
                .buttonStyle(.borderedProminent).disabled(normalizeCode(code)?.count != 8)
        } header: {
            Text("输入临时连接码")
        } footer: {
            Text("请对方打开 GG远程的「本机」页，提供 8 位临时码。临时连接不会保存设备。若对方开启确认，需要在 30 秒内允许。")
        }
    }
}

/// 八位短码。显示时在中间加一条短横，校验时忽略。
struct CodeField: View {
    @Binding var code: String

    var body: some View {
        VStack(alignment: .leading) {
            TextField("XXXX-XXXX", text: $code)
                .font(.title2.monospaced()).kerning(2)
                .keyboardType(.asciiCapable).textInputAutocapitalization(.characters).autocorrectionDisabled()
                .accessibilityIdentifier("code")
                .onChange(of: code) { _, value in
                    // 粘贴整段非法文本时原样留下并禁用提交，不能沿用原来填好的号码。
                    let next = normalizeCode(value).map(\.groupedCode) ?? String(value.prefix(32))
                    if next != value { code = next }
                }
            if normalizeCode(code) == nil { Text("请输入有效的 8 位短码").font(.caption).foregroundStyle(Color.danger) }
        }
    }
}

struct PairSheet: View {
    @Environment(AppModel.self) private var model
    @State private var typed = ""

    var body: some View {
        let pair = model.pair ?? PairState()
        NavigationStack {
            Form {
                Section {
                    Picker("配对方式", selection: Binding { pair.local } set: { model.showPair(local: $0) }) {
                        Text("本机配对码").tag(true)
                        Text("输入对方配对码").tag(false)
                    }
                    .pickerStyle(.segmented).listRowBackground(Color.clear).listRowInsets(EdgeInsets())
                }
                if pair.local { mine(pair) } else { theirs(pair) }
            }
            .navigationTitle("添加设备").navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .cancellationAction) { Button("关闭", systemImage: "xmark") { model.hidePair() } } }
        }
        .presentationDetents([.medium, .large])
    }

    private func mine(_ pair: PairState) -> some View {
        TimelineView(.periodic(from: .now, by: 0.5)) { context in
            let seconds = Int(max(0, pair.expires?.timeIntervalSince(context.date) ?? 0).rounded(.up))
            VStack(spacing: 14) {
                Text(seconds > 0 ? pair.code : "····-····").font(.system(size: 34, weight: .bold, design: .monospaced))
                    .minimumScaleFactor(0.6).lineLimit(1).accessibilityIdentifier("pair-code")
                Text(seconds > 0 ? "\(seconds.durationText) 后过期，到时自动换码" : "仅向信任的设备提供配对码")
                    .font(.footnote.monospacedDigit()).foregroundStyle(.secondary)
                if !pair.text.isEmpty { Text(pair.text).font(.footnote).foregroundStyle(pair.error ? Color.danger : .success) }
                HStack {
                    Button("重新生成") { model.startPair(nil) }.buttonStyle(.bordered).disabled(pair.busy)
                    Button("复制配对码", systemImage: "doc.on.doc") { model.journal.copy(pair.code, sensitive: true) }
                        .buttonStyle(.borderedProminent).disabled(seconds == 0)
                }
            }
            .frame(maxWidth: .infinity).padding(.vertical, 10)
        }
    }

    private func theirs(_ pair: PairState) -> some View {
        Section {
            CodeField(code: $typed).disabled(pair.busy)
            Button { model.startPair(normalizeCode(typed)) } label: {
                Label("确认配对", systemImage: "link").frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent).disabled(normalizeCode(typed)?.count != 8 || pair.busy)
        } footer: {
            if !pair.text.isEmpty { Text(pair.text).foregroundStyle(pair.error ? Color.danger : .secondary) }
        }
    }
}
