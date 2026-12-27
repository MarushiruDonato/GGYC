import Foundation

/// 测试用：在本机模拟延迟、丢包和限速。含义见 netsim 库的 NetworkSim。
struct NetworkSim: Equatable {
    /// 延迟怎么起伏、丢包怎么成串，取自第几种现成网络。0 是自己选的延迟和丢包。
    var kind = 0
    var delay = 0
    /// 千分之几。
    var loss = 0
    /// kbps，空为不限制。
    var limit: Int?
    var queues = false

    struct Preset: Equatable {
        let label: String
        let delay: Int
        let loss: Int
    }

    /// 有哪些选项由原生端给出，和电脑端是同一份。
    struct Options {
        let presets: [Preset]
        let delays: [Int]
        let losses: [Int]
        let limits: [Int?]

        init(_ json: JSON = JSON()) {
            func numbers(_ key: String) -> [Int?] { (json.raw[key] as? [Any] ?? []).map { ($0 as? NSNumber)?.intValue } }
            presets = json.objects("presets").map { Preset(label: $0.text("label"), delay: $0.int("delay"), loss: $0.int("loss")) }
            delays = numbers("delays").compactMap(\.self)
            losses = numbers("losses").compactMap(\.self)
            limits = numbers("limits")
        }
    }

    /// 正好是哪种现成网络，改过延迟或丢包就不算。
    func preset(in presets: [Preset]) -> Int? {
        presets.indices.contains(kind) && presets[kind].delay == delay && presets[kind].loss == loss ? kind : nil
    }

    mutating func use(_ index: Int, of presets: [Preset]) {
        (kind, delay, loss) = (index, presets[index].delay, presets[index].loss)
    }

    var json: [String: Any] { ["kind": kind, "delay": delay, "loss": loss, "limit": limit ?? NSNull(), "queues": queues] }

    /// 正在模拟什么，不模拟时为“不模拟”。
    func summary(_ presets: [Preset]) -> String {
        let link = preset(in: presets).map { presets[$0].label } ?? "\(delay) ms · \(Self.lossLabel(loss))"
        return Self.join(delay == 0 && loss == 0 ? nil : link, limit) ?? link
    }

    private static func join(_ link: String?, _ limit: Int?) -> String? {
        let parts = [link, limit.map { "限 \($0 / 1000) Mbps" }].compactMap(\.self)
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    /// 性能角标的数据里写着正在模拟什么，没有模拟时为空。
    static func describe(_ hud: JSON) -> String? {
        join(hud.has("sim") ? hud.text("sim") : nil, hud.has("limit") ? hud.int("limit") : nil)
    }

    /// 千分之几写成百分数：5 → 0.5%，10 → 1%。
    static func lossLabel(_ permille: Int) -> String {
        permille % 10 == 0 ? "\(permille / 10)%" : "\(permille / 10).\(permille % 10)%"
    }
}
