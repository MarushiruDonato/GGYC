import SwiftUI

struct DiagnosticsView: View {
    @Environment(AppModel.self) private var model
    @State private var reveal = false

    var body: some View {
        NavigationStack {
            Form {
                if !model.doctorError.isEmpty {
                    Section { Note(text: model.doctorError, color: .danger, symbol: "exclamationmark.triangle") }
                } else if let report = model.report {
                    result(report)
                } else {
                    Section {
                        HStack(spacing: 12) {
                            ProgressView()
                            VStack(alignment: .leading) {
                                Text("正在分析当前网络").font(.headline)
                                Text("检测信令、NAT 类型和公网地址…").font(.footnote).foregroundStyle(.secondary)
                            }
                        }
                    }
                }
                Section {
                    Button { model.journal.copy(model.selfId) } label: {
                        HStack {
                            Text("本机设备 ID")
                            Spacer()
                            Text(model.selfId.shortId).font(.footnote.monospaced())
                            Image(systemName: "doc.on.doc").font(.footnote)
                        }
                    }
                    .foregroundStyle(.primary)
                } footer: {
                    Text("到某台电脑的实际延迟、丢包和上下行带宽，请在已配对设备的详情页点「测速」。")
                }
            }
            .navigationTitle("网络诊断")
            .toolbar {
                Button("重新检测", systemImage: "arrow.clockwise") { model.diagnose(force: true) }.disabled(model.diagnosing)
            }
            .task(id: model.selfId) { model.diagnose() }
        }
    }

    private func address(_ text: String) -> String { reveal ? text : text.maskedAddress }

    @ViewBuilder private func result(_ report: JSON) -> some View {
        let signal = report.bool("signaling"), fixed = report.text("nat") == "映射固定"
        let tone: Color = !signal ? .danger : fixed ? .success : .warning
        Section {
            HStack(alignment: .top, spacing: 12) {
                Image(systemName: signal && fixed ? "checkmark.seal.fill" : "exclamationmark.triangle.fill").font(.title2)
                VStack(alignment: .leading, spacing: 4) {
                    Text(report.text("verdict")).font(.headline)
                    Text(report.text("detail")).font(.footnote).foregroundStyle(.secondary)
                }
            }
            .foregroundStyle(tone).padding(.vertical, 4)
        }
        .listRowBackground(tone.opacity(0.1))
        Section("网络") {
            LabeledContent("信令服务") { Text(signal ? "已连接" : "未连接").foregroundStyle(signal ? Color.success : .danger) }
            LabeledContent("NAT 类型", value: report.text("nat"))
            LabeledContent("公网 IPv4 · \(model.journal.networkLabel)", value: address(report.text("ip", "未测出")))
            let lan = report.strings("lan").map(address).joined(separator: "\n")
            if !lan.isEmpty { LabeledContent("局域网地址", value: lan) }
            LabeledContent("公网 IPv6", value: address(report.text("ipv6", "不可用")))
        }
        .monospacedDigit()
        Section {
            Toggle("显示完整地址", isOn: $reveal)
            Button("复制完整诊断", systemImage: "doc.on.doc") { model.journal.copy(report.text("text"), sensitive: true) }
        }
    }
}

struct ProbeView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        if let state = model.probe {
            NavigationStack {
                Form {
                    Section {
                        Steps(titles: ["建立直连", "空载延迟", "下行带宽", "上行带宽"], step: state.step,
                              finished: !state.running && !state.interrupted).padding(.vertical, 6)
                        Note(text: state.text, color: state.interrupted ? .warning : .secondary)
                    }
                    if let bars = state.results?.raw["bars"] as? [Any], !bars.isEmpty { Section("往返延迟") { LatencyCurve(bars: bars) } }
                    latency(state.results?.object("latency"))
                    bandwidth("下行 · 电脑到本机", state.results?.object("down"), state.results?.text("suggestion") ?? "")
                    bandwidth("上行 · 本机到电脑", state.results?.object("up"), "")
                    if let route = state.route { link(route) }
                    Section {} footer: { Text("结果仅供参考，关闭即清除，不会修改连接预设。") }
                }
                .monospacedDigit()
                .navigationTitle(state.device.name).navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button(state.running ? "取消测试" : "关闭") { state.running ? model.stopTest() : model.dismissTest() }
                    }
                }
            }
            .interactiveDismissDisabled(state.running)
        }
    }

    private func latency(_ data: JSON?) -> some View {
        Section("空载延迟") {
            if let data {
                LabeledContent("平均 / 最低 / 最高", value: ["avg", "min", "max"].map { data.number($0).metric() }.joined(separator: " / ") + " ms")
                LabeledContent("抖动", value: data.number("jitter").metric(" ms"))
                LabeledContent("丢包", value: data.number("loss").metric("%", digits: 2))
            } else { Text("未测出").foregroundStyle(.secondary) }
        }
    }

    private func bandwidth(_ title: String, _ data: JSON?, _ suggestion: String) -> some View {
        Section(title) {
            if let data {
                LabeledContent("稳定可用", value: (data.bool("ceiling") ? "≥ " : "") + data.text("stable", "未测出"))
                LabeledContent("峰值", value: data.text("peak", "未测出"))
                LabeledContent("满载延迟上涨", value: data.number("rise").metric(" ms"))
                LabeledContent("满载丢包", value: data.number("loss").metric("%", digits: 2))
                if !suggestion.isEmpty { Note(text: suggestion, color: .success, symbol: "lightbulb") }
            } else { Text("未测出").foregroundStyle(.secondary) }
        }
    }

    private func link(_ route: JSON) -> some View {
        Section("线路与 NAT") {
            LabeledContent(route.text("route"), value: route.text("addr"))
            if route.bool("direct") {
                LabeledContent("打洞", value: "局域网直连，没有打洞")
            } else {
                LabeledContent("打洞轮次", value: route.text("rounds"))
                LabeledContent("探测 / 信令 / 直连", value: ["stun", "signal", "connect"].map { route.text($0, "—") }.joined(separator: " / ") + " ms")
                LabeledContent("本机", value: route.text("local", "未测出"))
                LabeledContent("对方", value: route.text("remote", "未测出"))
                LabeledContent("本机 IPv6", value: route.text("local6", "—"))
                LabeledContent("对方 IPv6", value: route.text("remote6", "—"))
            }
        }
    }
}

/// 每根竖条是一次往返，颜色区分阶段，红色占满表示丢包。
struct LatencyCurve: View {
    let bars: [Any]
    private static let names = ["空载", "下行", "上行", "丢包"]
    private static let colors: [Color] = [.gray, .blue, .violetText, .danger]

    var body: some View {
        let samples = bars.map { ($0 as? [NSNumber]).flatMap { $0.count > 1 ? (stage: $0[0].intValue, rtt: $0[1].doubleValue) : nil } }
        let peak = max(1, samples.compactMap { $0?.rtt }.max() ?? 1)
        VStack(alignment: .leading) {
            HStack {
                ForEach(0..<4) { i in
                    Label { Text(Self.names[i]) } icon: { Circle().fill(Self.colors[i]).frame(width: 7, height: 7) }
                }
                Spacer()
                Text("峰值 \(Optional(peak).metric(" ms"))")
            }
            .font(.caption2).foregroundStyle(.secondary)
            Canvas { context, size in
                let width = size.width / CGFloat(max(1, samples.count))
                for (i, sample) in samples.enumerated() {
                    guard let sample else { continue }
                    let lost = sample.rtt < 0
                    let height = lost ? size.height : max(2, sample.rtt / peak * size.height)
                    let color = lost ? Self.colors[3] : Self.colors[min(2, max(0, sample.stage - 1))]
                    context.fill(Path(CGRect(x: width * CGFloat(i), y: size.height - height, width: width * 0.76, height: height)), with: .color(color))
                }
            }
            .frame(height: 78).accessibilityHidden(true)
        }
    }
}
