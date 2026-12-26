import SwiftUI

/// 设备详情、默认预设和会话中的画质面板共用。
struct PresetForm: View {
    let preset: Preset
    var codecs = VideoCodec.allCases
    /// 会话中点分辨率即使没变也要通知，见 `SessionController.change`。
    var pickResolution: ((Preset) -> Void)?
    let change: (Preset) -> Void

    private func bind<T>(_ key: WritableKeyPath<Preset, T>) -> Binding<T> {
        Binding { preset[keyPath: key] } set: {
            var next = preset
            next[keyPath: key] = $0
            change(next)
        }
    }

    private var resolution: Binding<Int> {
        Binding { preset.follow ? 0 : preset.height } set: {
            var next = preset
            next.follow = $0 == 0
            if $0 != 0 { next.height = $0 }
            (pickResolution ?? change)(next)
        }
    }

    var body: some View {
        Picking(title: "分辨率", values: [0] + Preset.heights, value: resolution) { $0 == 0 ? "跟随" : $0.resolution }
        Picking(title: "帧率", values: Preset.rates, value: bind(\.fps)) { "\($0)" }
        Picking(title: "画质", values: [false, true], value: bind(\.high)) { $0 ? "高清" : "标准" }
        Picking("编码", bind(\.codec), in: codecs)
        Picking("延迟模式 · \(preset.latency.detail)", bind(\.latency))
        Toggle("线路太差时自动降低分辨率", isOn: bind(\.autoResolution))
        Toggle("远程声音", isOn: bind(\.audio))
        Stepper(value: bind(\.offset), in: -200...300, step: 5) {
            LabeledContent("声音偏移") { Text("\(preset.offset) ms").monospacedDigit() }
        }
    }
}
