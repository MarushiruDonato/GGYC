import Observation
import UIKit

/// 应用持有一个会话。界面只借用画面图层，旋转、后台和画中画都不影响网络连接。
@Observable
final class SessionController {
    private(set) var state: SessionState?
    /// 测试用，不保存：重启应用后恢复为不模拟。
    private(set) var networkSim = NetworkSim()
    /// 初始化之后才有。
    var simOptions = NetworkSim.Options()
    private(set) var settings: Settings
    private(set) var router = InputRouter(sensitivity: 1) { _, _, _ in false }
    private(set) var output = VideoOutput()
    /// 会话是否铺满屏幕。画中画时可以收起来看设备列表。
    var presented = false
    var handle = HandlePosition(dock: .right)
    var hudCorner = HudCorner(right: true, bottom: true)
    private(set) var pipActive = false
    private var hintAfter: TimeInterval = 0

    @ObservationIgnored private let app: Journal
    @ObservationIgnored private let prefs: Preferences
    @ObservationIgnored private let videoQueue = DispatchQueue(label: "io.ggyc.video", qos: .userInteractive)
    @ObservationIgnored private let audioQueue = DispatchQueue(label: "io.ggyc.audio", qos: .userInteractive)
    @ObservationIgnored private var video: VideoDecoder?
    @ObservationIgnored private var audio: OpusAudio?
    @ObservationIgnored private var attemptTask: Task<Void, Never>?
    @ObservationIgnored private var idleTask: Task<Void, Never>?
    @ObservationIgnored private var watchdog: Task<Void, Never>?
    @ObservationIgnored private var hideTask: Task<Void, Never>?
    @ObservationIgnored private var background = UIBackgroundTaskIdentifier.invalid
    @ObservationIgnored private(set) var pip: PictureInPicture?

    @ObservationIgnored private var foreground = true
    @ObservationIgnored private var lastInput: TimeInterval = 0
    @ObservationIgnored private var lastEpoch: Int64 = -1
    @ObservationIgnored private var verified = false
    @ObservationIgnored private var streamed = false
    /// 被控端正在恢复画面。这段时间没有首帧是正常的，由原生会话判断恢复是否超时。
    @ObservationIgnored private var hostRecovering = false
    @ObservationIgnored private var paired: String?
    @ObservationIgnored private var initial = Preset()
    @ObservationIgnored private var lastLink: LastLink?

    var linkChanged: (String) -> Void = { _ in }

    init(app: Journal, prefs: Preferences) {
        self.app = app
        self.prefs = prefs
        settings = prefs.settings()
    }

    private var now: TimeInterval { ProcessInfo.processInfo.systemUptime }
    /// 画面有地方显示。后台没有画中画时停止收视频，声音照常。
    private var visible: Bool { foreground || pipActive }

    var showBandwidthHint: Bool { now >= hintAfter }
    func dismissBandwidthHint() { hintAfter = now + 300 }

    // MARK: 开始与重试

    func start(_ target: Target, preset: Preset, settings: Settings, watch: Bool, paired: String?) {
        guard state == nil else { return presented = true }
        self.settings = settings
        self.paired = paired
        initial = preset
        handle = HandlePosition(dock: settings.dock)
        hudCorner = HudCorner(right: true, bottom: true)
        hintAfter = 0
        output = VideoOutput()
        pip = PictureInPicture(output.layer, automatic: settings.autoPip) { [weak self] in self?.pipChanged($0) }
        router = InputRouter(sensitivity: settings.sensitivity) { [weak self] in self?.input($0, $1, $2) ?? false }
        router.view.mode = settings.scale
        state = SessionState(target: target, preset: preset, mode: watch ? .watch : settings.mode)
        presented = true
        Orientation.lock(.landscape)
        retry()
    }

    func retry() {
        guard let current = state, current.phase != .ended else { return }
        router.release()
        verified = false
        streamed = false
        lastLink = nil
        lastInput = now
        idleTask?.cancel()
        if settings.idleMinutes > 0 {
            idleTask = Task { [weak self] in
                while !Task.isCancelled {
                    try? await Task.sleep(for: .seconds(5))
                    guard let self, !Task.isCancelled else { return }
                    if now - lastInput >= Double(settings.idleMinutes) * 60 {
                        app.toast("长时间无操作，已断开会话")
                        return disconnect()
                    }
                }
            }
        }
        connect(0)
    }

    private func connect(_ retry: Int) {
        cancelAttempt()
        router.textSender = nil
        guard var current = state else { return }
        lastEpoch = -1
        hostRecovering = false
        current.phase = retry == 0 ? .connecting : .reconnecting
        current.message = retry == 0 ? "正在联系对方…" : "正在重新建立直连…"
        current.retry = retry
        current.step = 0
        current.id = 0
        current.hud = nil
        current.cursor = nil
        current.cursorVisible = true
        current.route = ""
        current.rounds = 0
        current.warning = ""
        state = current
        app.record(retry == 0 ? "发起连接" : "重新连接 \(retry)/3")
        attemptTask = Task { [weak self] in
            if retry > 0 { try? await Task.sleep(for: .milliseconds(750 * retry)) }
            await attempt({ self?.lost($0) }) {
                guard let self else { return }
                let outcome = try await Bridge.run([
                    "kind": "connect", "target": current.target.json, "name": self.settings.name,
                    "control": current.mode != .watch, "preset": current.preset.json, "codecs": VideoDecoder.supported,
                    "sim": self.networkSim.json,
                ], started: { id in
                    self.state?.id = id
                    Bridge.action(id, "foreground", ["enabled": self.foreground])
                    self.startVideo()
                }, event: { self.event($0) })
                if outcome.bool("ended") {
                    self.fail(outcome.text("message", "远程电脑已结束本次会话。"), ended: true)
                } else if outcome.bool("closed") {
                    self.disconnect()
                } else {
                    self.lost("远程连接已中断")
                }
            }
        }
    }

    private func event(_ e: JSON) {
        guard let s = state else { return }
        switch e.kind {
        case "progress":
            state?.step = e.int("step")
            state?.message = e.text("text")
        case "input_capabilities":
            let id = s.id
            router.textSender = e.bool("unicode") ? { [weak self] in self?.sendText(id, $0) ?? false } : nil
        case "linked":
            verified = e.bool("verified") && paired != nil
            state?.route = e.text("route")
            state?.rounds = e.int("rounds")
            state?.warning = e.text("warning")
            app.record("直连建立 · \(e.text("route"))")
            if s.preset.audio { startAudio() }
            waitForFrame()
        case "recovering":
            guard Int64(e.int("epoch")) > lastEpoch, !s.terminal else { return }
            app.record("暂停输入，等待恢复画面")
            state?.phase = .recovering
            state?.message = "远程画面正在恢复，已暂停控制"
            hostRecovering = e.bool("active")
            waitForFrame()
        case "hud":
            state?.hud = e
            // “上次线路”会存下来，不能把模拟的延迟当成真的
            if s.connected, e.has("profile"), paired != nil, NetworkSim.describe(e) == nil {
                lastLink = LastLink(route: e.text("route"), rtt: e.number("rtt"), rounds: s.rounds)
            }
        case "files":
            state?.files = e.bool("supported")
        case "visible":
            state?.cursorVisible = e.bool("visible")
        case "cursor":
            if let cursor = RemoteCursor(e) { state?.cursor = cursor }
        default: break
        }
    }

    private func lost(_ reason: String) {
        guard let s = state else { return }
        if let retry = s.nextRetry(verified: verified, streamed: streamed) { connect(retry) } else { fail(reason) }
    }

    // MARK: 画面与声音

    private func waitForFrame() {
        watchdog?.cancel()
        guard !hostRecovering, visible, let s = state, s.linked, !s.connected else { return }
        watchdog = Task { [weak self] in
            try? await Task.sleep(for: .seconds(12))
            guard !Task.isCancelled, let self, let id = state?.id else { return }
            app.record("首帧超时，请求关键帧")
            Bridge.action(id, "keyframe")
            try? await Task.sleep(for: .seconds(8))
            guard !Task.isCancelled else { return }
            fail("已连接，但没有可显示的画面。请在电脑上检查采集与编码，或试用 H.264 和较低分辨率。")
        }
    }

    private func startVideo() {
        guard visible, let s = state, s.id != 0, !s.terminal else { return }
        video?.stop()
        if s.connected { recovering("正在恢复画面…") }
        let decoder = VideoDecoder(id: s.id, output: output) { [weak self] in self?.decoded($0, id: s.id) }
        video = decoder
        Bridge.action(s.id, "surface", ["enabled": true])
        waitForFrame()
        videoQueue.async { decoder.run() }
    }

    private func stopVideo() {
        guard let running = video else { return }
        app.record("暂停接收画面")
        running.stop()
        video = nil
        watchdog?.cancel()
        guard let s = state else { return }
        Bridge.action(s.id, "surface", ["enabled": false])
        if s.connected { recovering("正在恢复画面…") }
    }

    private func recovering(_ message: String) {
        state?.phase = .recovering
        state?.message = message
        router.release()
    }

    private func decoded(_ update: VideoDecoder.Update, id: Int64) {
        guard let s = state, s.id == id, !s.terminal else { return }
        switch update {
        case .preparing:
            guard s.connected else { return }
            recovering("正在切换画面，已暂停控制")
            waitForFrame()
        case .firstFrame(let epoch, let width, let height, let codec):
            guard Bridge.action(id, "displayed", ["epoch": epoch]) else { return }
            lastEpoch = epoch
            hostRecovering = false
            watchdog?.cancel()
            if !streamed { app.record("首帧已显示 · \(codec) · \(width)×\(height)") }
            streamed = true
            state?.phase = .playing
            state?.retry = 0
            state?.message = "正在串流"
            state?.size = CGSize(width: width, height: height)
            UIApplication.shared.isIdleTimerDisabled = settings.stayAwake
        case .failed(let reason):
            fail("视频解码失败。\(reason)")
        }
    }

    private func startAudio() {
        guard let id = state?.id else { return }
        audio?.stop()
        let player = OpusAudio(id: id) { [weak self] reason in
            guard let self, let preset = state?.preset else { return }
            app.record("声音播放失败 · \(reason)")
            app.toast("声音播放失败，已切为静音")
            var muted = preset
            muted.audio = false
            change(muted)
        }
        audio = player
        audioQueue.async { player.run() }
    }

    // MARK: 前后台与画中画

    /// `leaving` 为假时应用还在前台，只是被别的页面盖住了。
    func setForeground(_ enabled: Bool, leaving: Bool = true) {
        guard foreground != enabled else { return }
        foreground = enabled
        hideTask?.cancel()
        guard let s = state else { return }
        app.record(enabled ? "回到前台" : leaving ? "进入后台" : "会话被盖住")
        if !enabled { router.release() }
        Bridge.action(s.id, "foreground", ["enabled": enabled])
        if enabled {
            endBackgroundTask()
            audio?.resume()
            if video == nil { startVideo() }
            return
        }
        // 没有声音也没有画中画时，系统很快会挂起应用。多要一点时间，短暂切走再回来不用重连
        if leaving, background == .invalid {
            background = UIApplication.shared.beginBackgroundTask { [weak self] in self?.endBackgroundTask() }
        }
        // 自动画中画稍晚才开始，等它一下再决定停不停画面
        hideTask = Task { [weak self] in
            try? await Task.sleep(for: .seconds(1))
            if !Task.isCancelled, let self, !visible { stopVideo() }
        }
    }

    private func endBackgroundTask() {
        guard background != .invalid else { return }
        UIApplication.shared.endBackgroundTask(background)
        background = .invalid
    }

    private func pipChanged(_ event: PictureInPicture.Event) {
        switch event {
        case .started:
            app.record("画中画已打开")
            pipActive = true
            router.release()
            presented = false
            if video == nil { startVideo() }
        case .stopped:
            app.record("画中画已关闭")
            pipActive = false
            if !visible { stopVideo() }
        case .restore:
            presented = true
        case .failed(let reason):
            pipActive = false
            app.record("画中画未能打开 · \(reason)")
            app.toast("画中画未能打开")
        }
    }

    func togglePip() {
        guard let pip, pip.possible else { return app.toast("这台设备暂时不能使用画中画") }
        pip.start()
    }

    /// 从画中画或设备列表回到全屏。
    func present() {
        presented = true
        pip?.stop()
    }

    func networkChanged() {
        // 默认网络变化不代表已有连接断开。真正掉线由连接任务报告。
        Task {
            await attempt({ _ in app.record("网络切换通知未送达") }) { _ = try await Bridge.request(["op": "network_change"]) }
        }
    }

    // MARK: 操作

    private func canControl(_ s: SessionState) -> Bool { foreground && presented && s.connected && s.mode != .watch }

    private func sendText(_ id: Int64, _ text: String) -> Bool {
        guard let s = state, s.id == id, canControl(s), Bridge.action(id, "text", ["text": text]) else { return false }
        lastInput = now
        return true
    }

    @discardableResult
    func input(_ kind: Int32, _ a: Int32 = 0, _ b: Int32 = 0) -> Bool {
        guard let s = state, s.id != 0, kind == 5 || canControl(s), ggyc_input(s.id, kind, a, b) else { return false }
        if kind != 5 { lastInput = now }
        return true
    }

    func setMode(_ mode: ControlMode) {
        guard let s = state else { return }
        router.release()
        state?.mode = mode
        Bridge.action(s.id, "control", ["enabled": mode != .watch])
    }

    func setMonitor(_ index: Int) {
        guard let s = state else { return }
        router.release()
        Bridge.action(s.id, "monitor", ["index": index])
    }

    /// 会话中立即生效，没有会话时留给之后的连接。
    func simulate(_ sim: NetworkSim) {
        networkSim = sim
        guard let s = state, !s.terminal, s.id != 0 else { return }
        if !Bridge.action(s.id, "network_sim", ["sim": sim.json]) { app.record("模拟网络没有生效") }
    }

    /// `picked`：用户点的是分辨率，和记着的一样也要告诉原生端，因为实际可能正临时降了档。
    func change(_ preset: Preset, picked: Bool = false) {
        guard let s = state else { return }
        state?.preset = preset
        var same = preset
        same.hud = s.preset.hud
        if picked || same != s.preset {
            Bridge.action(s.id, "preset", ["preset": preset.json, "picked": picked])
        }
        if s.preset.audio != preset.audio {
            if preset.audio {
                startAudio()
            } else {
                audio?.stop()
                audio = nil
            }
        }
        if let paired { prefs.savePreset(paired, preset.persisting(over: initial)) }
    }

    /// 设置页里的操控偏好立即生效。会话自己的方向、模式和预设不变。
    func updateGestures(_ value: Settings) {
        guard let s = state else { return }
        if settings.pinchZoom, !value.pinchZoom { router.view = router.view.resetZoom() }
        if settings.hardwareInput, !value.hardwareInput { router.release() }
        let (idle, name) = (settings.idleMinutes, settings.name)
        settings = value
        settings.idleMinutes = idle
        settings.name = name
        router.sensitivity = value.sensitivity
        pip?.automatic = value.autoPip
        UIApplication.shared.isIdleTimerDisabled = value.stayAwake && s.connected
    }

    // MARK: 结束

    private func cancelAttempt() {
        video?.stop()
        video = nil
        audio?.stop()
        audio = nil
        watchdog?.cancel()
        // 先让原生端停止接收输入，避免旧任务占用下一次连接的名额。close 支持重复调用。
        if let id = state?.id { Bridge.close(id) }
        attemptTask?.cancel()
        attemptTask = nil
    }

    private func finish() {
        cancelAttempt()
        idleTask?.cancel()
        hideTask?.cancel()
        endBackgroundTask()
        UIApplication.shared.isIdleTimerDisabled = false
        if let paired, let lastLink {
            prefs.saveLink(paired, lastLink)
            linkChanged(paired)
        }
    }

    private func fail(_ reason: String, ended: Bool = false) {
        guard let s = state else { return }
        state?.phase = ended ? .ended : .failed
        state?.message = reason
        app.record(ended ? "对方已结束会话" : "连接失败 · 阶段 \(s.step + 1)")
        pip?.stop()
        finish()
    }

    func disconnect() {
        guard state != nil else { return }
        finish()
        pip?.stop()
        pip = nil
        pipActive = false
        presented = false
        state = nil
        paired = nil
        output.clear()
        Orientation.lock(nil)
        app.record("会话已关闭")
    }
}

/// 性能角标停靠的角。
struct HudCorner: Equatable {
    var right: Bool
    var bottom: Bool
}

/// 边缘把手停靠的边和沿边的位置。
struct HandlePosition: Equatable {
    var dock: Dock
    var fraction: CGFloat = 0.46
}
