#if DEBUG
import SwiftUI

/// 联调用的启动参数，只在调试版里有：
/// `-page devices|connect|diagnostics|settings`、`-connect 地址`、`-mode pad|direct|watch`、
/// `-panel toolbar|keyboard|keys|quality|mode|monitors|disconnect`、`-codec h264|hevc`、`-portrait YES`、`-pair 配对码`。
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
        guard let addr = text("connect") else { return }
        if let codec = text("codec").flatMap(VideoCodec.init) {
            var next = model.settings
            next.preset.codec = codec
            next.mode = text("mode").flatMap(ControlMode.init) ?? .pad
            model.save(next)
        }
        model.connect(Target(name: "测试电脑", kind: .lan(addr: addr, expected: nil)))
        if UserDefaults.standard.bool(forKey: "portrait") { Orientation.lock(.portrait) }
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
