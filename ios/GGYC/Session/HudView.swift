import SwiftUI

/// 性能角标。单击切换样式，双击打开画质，长按后可拖到别的角。
/// 每秒都在变，又一直压在视频上，所以用普通底色，不用玻璃。
struct HudView: View {
    let state: SessionState
    let controller: SessionController
    let settings: () -> Void
    @State private var drag = CGSize.zero

    var body: some View {
        if let data = state.hud {
            let corner = controller.hudCorner
            GeometryReader { area in
                content(data)
                    .padding(.horizontal, 10).padding(.vertical, 7)
                    .background(.black.opacity(0.72), in: .rect(cornerRadius: 10))
                    .contentShape(.rect)
                    .offset(drag)
                    .onTapGesture(count: 2, perform: settings)
                    .onTapGesture {
                        var next = state.preset
                        next.hud = next.hud.next
                        controller.change(next)
                    }
                    .gesture(LongPressGesture(minimumDuration: 0.3).sequenced(before: DragGesture()).onChanged {
                        if case .second(_, let move?) = $0 { drag = move.translation }
                    }.onEnded { _ in
                        let x = (corner.right ? area.size.width : 0) + drag.width
                        let y = (corner.bottom ? area.size.height : 0) + drag.height
                        withAnimation(.snappy) {
                            controller.hudCorner = HudCorner(right: x > area.size.width / 2, bottom: y > area.size.height / 2)
                            drag = .zero
                        }
                    })
                    .frame(maxWidth: .infinity, maxHeight: .infinity,
                           alignment: Alignment(horizontal: corner.right ? .trailing : .leading, vertical: corner.bottom ? .bottom : .top))
                    .accessibilityElement(children: .combine).accessibilityIdentifier("hud")
            }
        }
    }

    @ViewBuilder private func content(_ data: JSON) -> some View {
        let loss = data.number("finalLoss")
        let ink: Color = (loss ?? 0) > 0 ? .warning : .white
        let rtt = data.number("rtt").metric(" ms")
        let profile = data.object("profile")
        let label = profile.map { "\($0.int("height").resolution) \($0.int("fps")) fps \($0.text("codec").uppercased())" } ?? state.preset.label
        // 正在模拟网络时要标明，免得把模拟的延迟、丢包当成真的
        let simulated = NetworkSim.describe(data), mark = simulated == nil ? "" : "（模拟）"
        if state.preset.hud == .compact {
            Text("\(simulated == nil ? "" : "模拟 · ")\(label) · \(rtt) · \(loss.metric("%", digits: 2))").font(.caption2.monospacedDigit()).foregroundStyle(ink)
        } else {
            VStack(alignment: .leading, spacing: 2) {
                Text("\(state.route) · \(label)").font(.caption.bold()).foregroundStyle(.white)
                line("时长", data.int("time").durationText)
                line("采集至解码", data.number("endToEnd").metric(" ms"))
                if let simulated { line("模拟网络", simulated, .warning) }
                line("RTT\(mark)", rtt)
                line("采 / 编 / 解", ["capture", "encode", "decode"].map { data.number($0).metric() }.joined(separator: " / ") + " ms")
                line("接收 / 帧率", data.number("rx").metric(" Mbps") + " / " + data.number("fps").metric(" fps", digits: 0))
                line("丢包 / 补发后\(mark)", data.number("loss").metric("%", digits: 2) + " / " + loss.metric("%", digits: 2), ink)
                history(data.raw["history"] as? [[Any]] ?? [])
            }
            .frame(width: 214)
        }
    }

    private func line(_ name: String, _ value: String, _ color: Color = .white) -> some View {
        HStack {
            Text(name).foregroundStyle(.white.opacity(0.75))
            Spacer()
            Text(value).foregroundStyle(color)
        }
        .font(.caption2.monospacedDigit())
    }

    /// 最近 30 秒的往返延迟，竖线表示丢失。
    private func history(_ points: [[Any]]) -> some View {
        Canvas { context, size in
            let values = points.map { (age: ($0.first as? NSNumber)?.doubleValue ?? 0, rtt: ($0.last as? NSNumber)?.doubleValue) }
            let peak = max(5, values.compactMap(\.rtt).max() ?? 5)
            var path = Path(), lost = Path(), drawing = false
            for value in values {
                let x = (1 - value.age / 30) * size.width
                guard let rtt = value.rtt else {
                    drawing = false
                    lost.move(to: CGPoint(x: x, y: 0))
                    lost.addLine(to: CGPoint(x: x, y: size.height))
                    continue
                }
                let point = CGPoint(x: x, y: size.height * (1 - rtt / peak))
                if drawing { path.addLine(to: point) } else { path.move(to: point) }
                drawing = true
            }
            context.stroke(lost, with: .color(.danger), lineWidth: 1)
            context.stroke(path, with: .color(.brandCyan), lineWidth: 1.4)
        }
        .frame(height: 29).accessibilityHidden(true)
    }
}
