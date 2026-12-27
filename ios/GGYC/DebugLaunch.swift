#if DEBUG
import SwiftUI

/// 联调用的启动参数，只在调试版里有：
/// `-page devices|connect|diagnostics|settings`、`-connect 地址`、`-mode pad|direct|watch`、
/// `-panel toolbar|keyboard|keys|quality|mode|monitors|disconnect`、`-codec h264|hevc`、`-portrait YES`、`-pair 配对码`、`-type 要输入的文字`、
/// `-sim 序号` 模拟第几种网络并限速 50 Mbps。
/// `-device 1` 选中第一台已配对设备，`-open YES` 再直接连接它。`-pip YES` 连上几秒后打开画中画。
enum DebugLaunch {
    private static func text(_ key: String) -> String? { UserDefaults.standard.string(forKey: key) }

    static func apply(_ model: AppModel) {
        switch text("page") {
        case "connect": model.page = .connect
        case "diagnostics": model.page = .diagnostics
        case "settings": model.page = .settings
        default: break
        }
        if let code = text("pair") { model.startPair(code) }
        if text("device") != nil, let device = model.devices.first {
            model.selected = device.id
            if UserDefaults.standard.bool(forKey: "open") { model.connect(Target(name: device.name, kind: .device(device.id))) }
        }
        if let index = text("sim").flatMap({ Int($0) }), model.session.simOptions.presets.indices.contains(index) {
            var sim = NetworkSim(limit: 50_000)
            sim.use(index, of: model.session.simOptions.presets)
            model.session.simulate(sim)
        }
        guard let addr = text("connect") else { return }
        if let codec = text("codec").flatMap(VideoCodec.init) {
            var next = model.settings
            next.preset.codec = codec
            next.mode = text("mode").flatMap(ControlMode.init) ?? .pad
            model.save(next)
        }
        // 同时给了 -device 时按已配对设备连接，断线后会自动重连
        let expected = text("device").flatMap { _ in model.devices.first?.id }
        model.connect(Target(name: "测试电脑", kind: .lan(addr: addr, expected: expected)))
        if UserDefaults.standard.bool(forKey: "portrait") { Orientation.lock(.portrait) }
        if UserDefaults.standard.bool(forKey: "pip") {
            Task {
                try? await Task.sleep(for: .seconds(4))
                model.session.togglePip()
            }
        }
        if let value = text("type") {
            Task {
                try? await Task.sleep(for: .seconds(4))
                let window = UIApplication.shared.connectedScenes.compactMap { ($0 as? UIWindowScene)?.keyWindow }.first
                guard let editor = window.flatMap({ Self.editor(in: $0) }) else { return model.journal.toast("没有找到输入框") }
                // 依次走组词、上屏、换行、空框退格
                editor.setMarkedText("ni hao", selectedRange: NSRange(location: 6, length: 0))
                try? await Task.sleep(for: .milliseconds(300))
                editor.insertText(value)
                editor.insertText("\n")
                editor.deleteBackward()
            }
        }
    }

    private static func editor(in view: UIView) -> RemoteEditor? {
        view as? RemoteEditor ?? view.subviews.lazy.compactMap { editor(in: $0) }.first
    }

    static var panel: SessionPanel? {
        let panels: [String: SessionPanel] = [
            "toolbar": .toolbar, "keyboard": .keyboard, "keys": .keys, "quality": .quality, "mode": .mode,
            "monitors": .monitors, "disconnect": .disconnect,
        ]
        return text("panel").flatMap { panels[$0] }
    }
}
#endif
