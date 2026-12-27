#if DEBUG
import SwiftUI

/// 联调用的启动参数，只在调试版里有：
/// `-page devices|connect|diagnostics|settings`、`-connect 地址`、`-mode pad|direct|watch`、
/// `-panel toolbar|keyboard|keys|quality|mode|monitors|disconnect`、`-codec h264|hevc`、`-portrait YES`、`-pair 配对码`、`-type 要输入的文字`、
/// `-sim 序号` 模拟第几种网络并限速 50 Mbps。
/// `-files 步骤,步骤` 打开第一台设备的文件传输，连上后依次执行，见 `run`。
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
        if let steps = text("files"), let device = model.devices.first {
            model.files.open(device)
            Task { await run(steps.split(separator: ",").map(String.init), model.files) }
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

    /// 每步写成 `动作:参数`，做完等一秒，末尾加 `!` 就不等：`cd`、`get`、`pick`、`rename`、`delete` 作用在远端，
    /// `lcd`、`send`、`lpick`、`lrename`、`ldelete` 作用在本机，参数是名称；`up`、`lup` 回上级；
    /// `yes` 确认删除，`yes:新名称` 确认改名；`local` 切到本机栏，`queue`、`hide` 展开和收起队列，`answer:keep_both` 回答同名文件，
    /// `copy:名称`、`paste`、`lpaste`、`mkdir:名称`、`pause`、`resume`、`wait:秒`、`close`，
    /// `outgoing:名称` 造一个文件当作选择器给的，`land` 转到横屏。
    private static func run(_ steps: [String], _ files: FilesController) async {
        while files.remote.path == nil { try? await Task.sleep(for: .milliseconds(100)) }
        for line in steps {
            let step = line.trimmingSuffix("!"), parts = step.split(separator: ":", maxSplits: 1).map(String.init), name = parts.count > 1 ? parts[1] : ""
            let side: Side = parts[0].hasPrefix("l") || parts[0] == "send" ? .local : .remote, pane = files.pane(side)
            let item = pane.folder.items.first { $0.name == name }
            switch parts[0] {
            case "cd", "lcd": files.go(side, files.paths(side).join(pane.path ?? "", name))
            case "up", "lup": files.up(side)
            case "get", "send": files.transfer(side, item.map { [$0] } ?? [])
            case "pick", "lpick": item.map(pane.toggle)
            case "rename", "lrename": item.map { files.askRename(side, $0) }
            case "delete", "ldelete": item.map { files.askDelete(side, [$0]) }
            case "yes":
                switch files.ask {
                case .rename(let side, let dir, let item): files.rename(side, dir, item, to: name)
                case .delete(let side, let dir, let items): files.delete(side, dir, items)
                case nil: files.say("没有要确认的操作")
                }
            case "local": files.side = .local
            case "queue": files.expanded = true
            case "hide": files.expanded = false
            case "answer": files.queue.conflict.map { files.resolve($0, name, always: false) }
            case "copy": item.map { files.copy(side, [$0]) }
            case "paste", "lpaste": files.paste(side)
            case "mkdir": files.mkdir(side, name)
            case "pause": files.pause()
            case "resume": files.resume()
            case "outgoing":
                // 当作选择器给的文件
                let file = URL.temporaryDirectory.appending(path: name)
                try? Data(count: 1_000_000).write(to: file)
                files.sendPicked([file])
            case "land": Orientation.lock(.landscape)
            case "wait": try? await Task.sleep(for: .seconds(Double(name) ?? 1))
            case "close": files.close()
            default: files.say("不认识的步骤：\(step)")
            }
            if step == line { try? await Task.sleep(for: .seconds(1)) }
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
