import SwiftUI

/// 设置页和会话的画质面板共用。
struct NetworkSimPanel: View {
    let sim: NetworkSim
    let options: NetworkSim.Options
    let change: (NetworkSim) -> Void
    @State private var open = false

    init(_ session: SessionController) {
        (sim, options, change) = (session.networkSim, session.simOptions, session.simulate)
    }

    private func bind<T>(_ get: @escaping (NetworkSim) -> T, _ set: @escaping (inout NetworkSim, T) -> Void) -> Binding<T> {
        Binding { get(sim) } set: {
            var next = sim
            set(&next, $0)
            change(next)
        }
    }

    var body: some View {
        DisclosureGroup(isExpanded: $open) {
            Text("在本机上模拟较差的网络，延迟会自然起伏，丢包时好时坏。会话中立即生效，同一条线路上的文件传输可能一起受影响。重启应用后恢复为不模拟。")
                .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            let preset = sim.preset(in: options.presets)
            pick("网络类型", bind { _ in preset } _: { if let index = $1 { $0.use(index, of: options.presets) } }) {
                ForEach(Array(options.presets.enumerated()), id: \.offset) { Text($1.label).tag(Int?.some($0)) }
                if preset == nil { Text("自选").tag(Int?.none) }
            }
            pick("增加延迟", bind(\.delay) { ($0.kind, $0.delay) = (0, $1) }) {
                // 现成网络的延迟、丢包不一定在选项里，也要显示出来
                ForEach(values(options.delays, sim.delay), id: \.self) { Text($0 == 0 ? "不加" : "\($0) ms").tag($0) }
            }
            pick("丢包率", bind(\.loss) { ($0.kind, $0.loss) = (0, $1) }) {
                ForEach(values(options.losses, sim.loss), id: \.self) { Text($0 == 0 ? "不丢" : NetworkSim.lossLabel($0)).tag($0) }
            }
            pick("限制带宽", bind(\.limit) { $0.limit = $1 }) {
                ForEach(options.limits, id: \.self) { limit in Text(limit.map { "\($0 / 1000) Mbps" } ?? "不限制").tag(limit) }
            }
            if sim.limit != nil {
                Picking(title: "超出带宽时", values: [false, true], value: bind(\.queues) { $0.queues = $1 }) { $0 ? "先排队" : "直接丢包" }
            }
        } label: {
            VStack(alignment: .leading, spacing: 3) {
                Text("模拟网络（测试）").foregroundStyle(Color.primary)
                Text(sim.summary(options.presets)).font(.caption)
                    .foregroundStyle(sim == NetworkSim(queues: sim.queues) ? Color.secondary : .warning)
            }
            .accessibilityElement(children: .combine).accessibilityIdentifier("network-sim")
        }
    }

    private func values(_ known: [Int], _ current: Int) -> [Int] {
        known.contains(current) ? known : (known + [current]).sorted()
    }

    private func pick<T: Hashable>(
        _ title: String, _ value: Binding<T>, @ViewBuilder _ choices: () -> some View
    ) -> some View {
        LabeledContent(title) { Picker(title, selection: value, content: choices).pickerStyle(.menu).labelsHidden() }
    }
}
