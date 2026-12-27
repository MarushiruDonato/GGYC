import Observation
import SwiftUI

enum Page: Hashable { case devices, connect, diagnostics, settings }

struct PairState {
    var local = true
    var code = ""
    var expires: Date?
    var text = ""
    var busy = false
    var error = false
}

struct ProbeState: Identifiable {
    let device: Device
    var id: String { device.id }
    var step = 0
    var text = "正在建立直连…"
    var route: JSON?
    var results: JSON?
    var running = true
    var interrupted = false
}

@Observable
final class AppModel {
    let journal: Journal
    let session: SessionController
    let files: FilesController
    @ObservationIgnored private let prefs: Preferences

    var page = Page.devices
    var selected: String?
    var temporary = false
    private(set) var settings: Settings
    private(set) var selfId = ""
    private(set) var devices: [Device] = []
    private var states: [String: DevicePresence] = [:]
    private(set) var hosts: [Host] = []
    private(set) var refreshing = false
    private(set) var scanning = false
    private(set) var scanError = ""
    private(set) var initError = ""
    private(set) var pair: PairState?
    private(set) var report: JSON?
    private(set) var doctorError = ""
    private(set) var diagnosing = false
    private(set) var probe: ProbeState?
    var renaming: Device?
    var unpairing: Device?
    private var presets: [String: Preset] = [:]
    private var links: [String: LastLink] = [:]

    @ObservationIgnored private var pairing: Task<Void, Never>?
    @ObservationIgnored private var pairTimeout: Task<Void, Never>?
    @ObservationIgnored private var testing: Task<Void, Never>?
    @ObservationIgnored private var diagnostic: Task<Void, Never>?
    @ObservationIgnored private var status: Task<Void, Never>?
    @ObservationIgnored private var refreshAgain = false
    @ObservationIgnored private var diagnosed = -1
    @ObservationIgnored private var foreground = true
    @ObservationIgnored private var orientation: UIInterfaceOrientationMask?

    init(prefs: Preferences = Preferences()) {
        self.prefs = prefs
        journal = Journal()
        session = SessionController(app: journal, prefs: prefs)
        files = FilesController(app: journal, prefs: prefs)
        settings = prefs.settings()
        journal.networkChanged = { [unowned self] in
            session.networkChanged()
            checkPresence(force: true)
            if page == .diagnostics { diagnose() }
        }
        session.linkChanged = { [unowned self] in links[$0] = prefs.lastLink($0) }
    }

    // MARK: 本机与设备

    func initialize() async {
        guard selfId.isEmpty else { return }
        initError = ""
        await attempt({ initError = $0 }) {
            let manager = FileManager.default
            var folder = Storage.identity
            try manager.createDirectory(at: folder, withIntermediateDirectories: true)
            // 身份只属于这台设备，恢复到另一台上会出现两个相同的设备 ID
            var values = URLResourceValues()
            values.isExcludedFromBackup = true
            try folder.setResourceValues(values)
            Storage.relocate(from: prefs.home, to: NSHomeDirectory(), tasks: folder.appending(path: "files"))
            prefs.home = NSHomeDirectory()
            load(try await Bridge.open(identity: folder, logs: Journal.logs))
            session.simOptions = NetworkSim.Options(try await Bridge.request(["op": "network_sims"]))
            journal.record("本机身份已加载")
        }
        checkPresence()
    }

    private func load(_ info: JSON) {
        selfId = info.text("id")
        devices = info.objects("devices").map {
            Device(id: $0.text("id"), name: $0.text("name"), platform: Platform(rawValue: $0.text("platform")), files: $0.bool("files"))
        }
        presets = [:]
        links = [:]
        for device in devices {
            presets[device.id] = prefs.preset(device.id)
            links[device.id] = prefs.lastLink(device.id)
        }
        if !devices.contains(where: { $0.id == selected }) { selected = nil }
    }

    var activeDevice: String? {
        if let state = session.state, !state.terminal { return state.target.device }
        return probe?.running == true ? probe?.device.id : nil
    }

    func presence(_ id: String) -> DevicePresence {
        if let state = session.state, state.target.device == id, let presence = state.presence { return presence }
        if let probe, probe.running, probe.device.id == id { return probe.route == nil ? .connecting : .testing }
        return states[id] ?? (refreshing ? .checking : .unknown)
    }

    func refresh() async {
        checkPresence(force: true)
        await status?.value
    }

    func pausePresence() {
        status?.cancel()
        status = nil
        refreshAgain = false
        // 切换到局域网页时仍要保留配对提示，不能又把对方标为已配对。
        states = states.filter { $0.value.pairingNotice != nil }
        refreshing = false
    }

    func checkPresence(force: Bool = false) {
        guard !selfId.isEmpty else { return }
        if status != nil {
            if force { refreshAgain = true }
            return
        }
        status = Task {
            var reload = force
            var focused = selected
            repeat {
                refreshAgain = false
                focused = selected
                if reload { refreshing = true }
                await attempt({ message in
                    states = [:]
                    if reload { journal.toast(message) }
                }) {
                    if reload { load(try await Bridge.request(["op": "info"])) }
                    guard !devices.isEmpty || reload else { return states = [:] }
                    let generation = journal.generation, active = activeDevice
                    let update: (JSON) -> Void = { [self] data in
                        guard !Task.isCancelled, generation == journal.generation, active == activeDevice,
                              let snapshot = data.object("states") else { return }
                        if let known = data.object("platforms") {
                            devices = devices.map {
                                var device = $0
                                device.platform = Platform(rawValue: known.text($0.id)) ?? $0.platform
                                return device
                            }
                        }
                        if let known = data.object("files") {
                            devices = devices.map {
                                var device = $0
                                device.files = known.bool($0.id, $0.files)
                                return device
                            }
                        }
                        states = Dictionary(uniqueKeysWithValues: devices.map {
                            ($0.id, DevicePresence(rawValue: snapshot.text($0.id)) ?? .unknown)
                        })
                    }
                    update(try await Bridge.run([
                        "kind": "online", "active": active ?? NSNull(), "selected": focused ?? NSNull(), "force": reload,
                    ], event: update))
                }
                if Task.isCancelled { return }
                reload = refreshAgain
            } while reload || focused != selected
            refreshing = false
            status = nil
        }
    }

    private func reloadDevices() async {
        status?.cancel()
        await status?.value
        status = nil
        checkPresence(force: true)
    }

    func discover() async {
        guard !scanning, !selfId.isEmpty else { return }
        scanning = true
        scanError = ""
        defer { scanning = false }
        await attempt({ scanError = $0 }) {
            hosts = try await Bridge.run(["kind": "discover"]).objects("hosts").map {
                Host(id: $0.text("id"), name: $0.text("name"), addr: $0.text("addr"), platform: Platform(rawValue: $0.text("platform")))
            }.filter { $0.id != selfId }
        }
    }

    func preset(_ id: String?) -> Preset { id.flatMap { presets[$0] } ?? settings.preset }
    func link(_ id: String) -> LastLink? { links[id] }
    func savePreset(_ id: String, _ value: Preset) {
        prefs.savePreset(id, value)
        presets[id] = value
    }

    func save(_ value: Settings) {
        settings = value
        prefs.save(value)
        session.updateGestures(value)
    }

    func rename(_ device: Device, _ name: String) {
        if device.id == selfId {
            var next = settings
            next.name = name
            return save(next)
        }
        edit(["op": "rename", "device": device.id, "name": name])
    }

    func forget(_ device: Device) {
        if session.state?.target.device == device.id { session.disconnect() }
        files.forget(device.id)
        edit(["op": "forget", "device": device.id]) { [self] in prefs.clear(device.id) }
    }

    private func edit(_ command: [String: Any], done: @escaping () -> Void = {}) {
        Task {
            await attempt({ journal.toast($0) }) {
                _ = try await Bridge.request(command)
                done()
                await reloadDevices()
            }
        }
    }

    // MARK: 连接

    func connect(_ target: Target, watch: Bool = false) {
        if probe?.running == true { return journal.toast("请等待网络测试结束") }
        if let state = session.state {
            if !state.terminal {
                session.present()
                if state.target != target { journal.toast("请先断开当前会话") }
                return
            }
            session.disconnect()
        }
        let paired = target.device.flatMap { id in devices.contains { $0.id == id } ? id : nil }
        if let paired { presets[paired] = prefs.preset(paired) }
        session.start(target, preset: preset(paired), settings: settings, watch: watch, paired: paired)
    }

    // MARK: 诊断与测速

    func diagnose(force: Bool = false) {
        guard !selfId.isEmpty, force || diagnosed != journal.generation || (report == nil && !diagnosing) else { return }
        diagnosed = journal.generation
        diagnostic?.cancel()
        diagnostic = Task {
            diagnosing = true
            doctorError = ""
            report = nil
            await attempt({ doctorError = $0 }) {
                let result = try await Bridge.run(["kind": "doctor"])
                report = result
                journal.record("完成网络诊断 · \(result.text("verdict"))")
            }
            if !Task.isCancelled { diagnosing = false }
        }
    }

    func startTest(_ device: Device) {
        if session.state?.terminal == true { session.disconnect() }
        if session.state != nil { return journal.toast("请先结束远程会话，再开始测速") }
        if probe?.running == true { return }
        probe = ProbeState(device: device)
        testing = Task {
            await attempt({ stopTest($0) }) {
                let result = try await Bridge.run(["kind": "probe", "name": settings.name, "device": device.id], event: { [self] e in
                    switch e.kind {
                    case "progress": probe?.text = e.text("text")
                    case "route": probe?.route = e
                    case "probe":
                        probe?.step = e.int("step")
                        probe?.text = e.text("text")
                        probe?.results = e
                    default: break
                    }
                })
                probe?.running = false
                probe?.step = 3
                probe?.text = "网络测试完成"
                probe?.results = result
            }
        }
    }

    func stopTest(_ reason: String = "测试已取消") {
        testing?.cancel()
        probe?.running = false
        probe?.interrupted = true
        probe?.text = reason
    }

    func dismissTest() {
        testing?.cancel()
        probe = nil
    }

    // MARK: 配对

    func showPair(local: Bool = true) {
        guard !selfId.isEmpty else { return }
        pairTimeout?.cancel()
        pairing?.cancel()
        pair = PairState(local: local)
        if local { startPair(nil) }
    }

    func hidePair() {
        pairTimeout?.cancel()
        pairing?.cancel()
        pair = nil
    }

    /// 文件页盖住会话时，画面先停下，把带宽让给传输。手机上会话锁着横屏，文件页跟随设备方向。
    func filesCovering(_ on: Bool) {
        guard session.presented else { return }
        if on { orientation = Orientation.mask }
        Orientation.lock(on ? nil : orientation)
        session.setForeground(!on && foreground, leaving: false)
    }

    /// 切到聊天应用分享本机码时，给已启动的监听留一分钟。
    func setForeground(_ enabled: Bool) {
        foreground = enabled
        session.setForeground(enabled && !files.presented, leaving: !enabled)
        files.setForeground(enabled)
        pairTimeout?.cancel()
        guard !enabled, let listener = pairing, !listener.isCancelled, pair?.local == true else { return }
        pairTimeout = Task {
            try? await Task.sleep(for: .seconds(60))
            if !Task.isCancelled { hidePair() }
        }
    }

    func startPair(_ code: String?) {
        pairTimeout?.cancel()
        let previous = pairing
        previous?.cancel()
        let local = code == nil
        pair = PairState(local: local, text: local ? "正在生成配对码…" : "正在联系对方…", busy: true)
        pairing = Task {
            await previous?.value
            await attempt({ pair = PairState(local: local, text: $0, error: true) }) {
                let task: [String: Any] = ["kind": local ? "listen" : "join", "code": code ?? NSNull(), "name": settings.name]
                let saved = try await Bridge.run(task, event: { [self] e in
                    switch e.kind {
                    case "code":
                        pair = PairState(
                            code: e.text("code"), expires: .now.addingTimeInterval(Double(e.int("seconds"))), text: "等待对方电脑输入配对码…")
                    case "progress": pair?.text = e.text("text")
                    default: break
                    }
                })
                pair = nil
                page = .devices
                journal.toast("已配对 \(saved.text("name"))")
                journal.record("完成配对")
                await reloadDevices()
            }
        }
    }
}
