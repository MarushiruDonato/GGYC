import SwiftUI

extension Optional where Wrapped == Double {
    func metric(_ unit: String = "", digits: Int = 1) -> String {
        map { String(format: "%.\(digits)f", $0) + unit } ?? "—"
    }
}

extension Int {
    var resolution: String { self == 1440 ? "2K" : self == 2160 ? "4K" : "\(self)p" }
    var durationText: String {
        self < 3600 ? String(format: "%d:%02d", self / 60, self % 60)
            : String(format: "%d:%02d:%02d", self / 3600, self / 60 % 60, self % 60)
    }
}

extension String {
    var shortId: String { count <= 12 ? self : prefix(4) + "…" + suffix(4) }

    var maskedAddress: String {
        if contains(":") { return (split(separator: ":").first ?? "") + ":…:" + (split(separator: ":").last ?? "") }
        let parts = split(separator: ".")
        return parts.count == 4 ? "\(parts[0]).\(parts[1]).••.\(parts[3])" : self
    }

    var groupedCode: String { count <= 4 ? self : prefix(4) + "-" + dropFirst(4) }
}

/// 与 `peerlink::code::ShortCode` 对齐。整段校验，不能把多余的字符截成另一个有效短码。
func normalizeCode(_ input: String) -> String? {
    var code = ""
    for raw in input.precomposedStringWithCompatibilityMapping.uppercased() {
        if raw.isWhitespace || "-－—_".contains(raw) { continue }
        switch raw {
        case "I", "L": code.append("1")
        case "O": code.append("0")
        case "U": return nil
        case "0"..."9", "A"..."Z": code.append(raw)
        default: return nil
        }
        if code.count > 8 { return nil }
    }
    return code
}

/// 界面上的分段选项。
protocol Choice: CaseIterable, Hashable, RawRepresentable where RawValue == String, AllCases == [Self] {
    var title: String { get }
}

enum ControlMode: String, Choice {
    case pad, direct, watch
    var title: String { switch self { case .pad: "触控板"; case .direct: "直触"; case .watch: "仅观看" } }
    var symbol: String { switch self { case .pad: "rectangle.and.hand.point.up.left"; case .direct: "hand.tap"; case .watch: "eye" } }
}

enum ScaleMode: String, Choice {
    case fit, fill, native
    var title: String { switch self { case .fit: "适应屏幕"; case .fill: "铺满"; case .native: "原始 1:1" } }
}

enum HudStyle: String, Choice {
    case detail, compact, hidden
    var title: String { switch self { case .detail: "详细"; case .compact: "精简"; case .hidden: "隐藏" } }
    var next: Self { switch self { case .detail: .compact; case .compact: .hidden; case .hidden: .detail } }
}

enum Dock: String, Choice {
    case left, right, top
    var title: String { switch self { case .left: "左侧"; case .right: "右侧"; case .top: "顶部" } }
}

enum VideoCodec: String, Choice {
    case auto, hevc, h264
    var title: String { switch self { case .auto: "自动"; case .hevc: "HEVC"; case .h264: "H.264" } }
    var wire: String? { self == .auto ? nil : rawValue }
}

enum LatencyMode: String, Choice {
    case low = "low_latency", balanced, smooth
    var title: String { switch self { case .low: "低延迟"; case .balanced: "均衡"; case .smooth: "流畅" } }
    var detail: String { switch self { case .low: "收齐即显"; case .balanced: "缓冲 20–50 ms"; case .smooth: "缓冲 50–150 ms" } }
}

struct Preset: Equatable {
    static let heights = [720, 1080, 1440, 2160]
    static let rates = [30, 60, 90, 120, 144]

    var height = 1080
    var fps = 60
    var follow = false
    var high = false
    var codec = VideoCodec.auto
    var latency = LatencyMode.low
    var audio = true
    var offset = 0
    var hud = HudStyle.compact
    /// 线路太差、画面出不来时，临时降低分辨率。
    var autoResolution = true

    var label: String {
        [follow ? "跟随" : height.resolution, "\(fps) fps", high ? "高清" : "标准", codec.title].joined(separator: " · ")
    }

    var json: [String: Any] {
        ["height": height, "fps": fps, "quality": high ? "high" : "standard", "follow": follow,
         "auto_resolution": autoResolution, "codec": codec.wire ?? NSNull(), "latency": latency.rawValue,
         "audio": audio, "offset": offset, "hud": hud.rawValue]
    }

    init() {}

    init(_ json: JSON) {
        let height = json.int("height"), fps = json.int("fps")
        if Self.heights.contains(height) { self.height = height }
        if Self.rates.contains(fps) { self.fps = fps }
        follow = json.bool("follow")
        autoResolution = json.bool("auto_resolution", true)
        high = json.text("quality") == "high"
        codec = VideoCodec(rawValue: json.text("codec")) ?? .auto
        latency = LatencyMode(rawValue: json.text("latency")) ?? .low
        audio = json.bool("audio", true)
        offset = min(300, max(-200, json.int("offset"))) / 5 * 5
        hud = HudStyle(rawValue: json.text("hud")) ?? .compact
    }

    /// 菜单里展示的是主机实际采用的档位。
    func negotiated(_ hud: JSON?) -> Preset {
        guard let hud, let profile = hud.object("profile") else { return self }
        var shown = self
        let height = profile.int("height"), fps = profile.int("fps")
        if Self.heights.contains(height) { shown.height = height }
        if Self.rates.contains(fps) { shown.fps = fps }
        shown.high = profile.text("quality", high ? "high" : "standard") == "high"
        shown.follow = hud.bool("follow", follow)
        shown.codec = VideoCodec(rawValue: profile.text("codec")) ?? codec
        return shown
    }

    /// 只记下用户改的项，没改的保留原来希望的值。
    /// `picked`：用户点的是分辨率。临时降档时，点的可能正好是展示的那一档，也要记下来。
    func applying(shown: Preset, edited: Preset, picked: Bool = false) -> Preset {
        var next = edited
        next.height = edited.height != shown.height || (!edited.follow && (picked || shown.follow)) ? edited.height : height
        next.fps = edited.fps != shown.fps ? edited.fps : fps
        next.high = edited.high != shown.high ? edited.high : high
        next.follow = picked || edited.follow != shown.follow ? edited.follow : follow
        next.codec = edited.codec != shown.codec ? edited.codec : codec
        return next
    }

    var lower: Preset? {
        var next = self
        next.follow = false
        if height > 720, let height = Self.heights.last(where: { $0 < height }) {
            next.height = height
        } else if fps > 30 {
            next.fps = 30
        } else {
            return nil
        }
        return next
    }

    /// 编码、延迟模式和声音开关只在当前会话生效，其他按设备记住。
    func persisting(over original: Preset) -> Preset {
        var next = self
        next.codec = original.codec
        next.latency = original.latency
        next.audio = original.audio
        return next
    }
}

struct Settings: Equatable {
    var name: String
    var preset = Preset()
    var mode = ControlMode.pad
    var sensitivity = 1.0
    var natural = true
    var pinchZoom = true
    var vibrate = true
    var keyHaptics = true
    var dock = Dock.right
    var hardwareInput = true
    var scale = ScaleMode.fit
    var stayAwake = true
    var autoPip = true
    var idleMinutes = 0
}

/// 写法与 `peerlink::Platform` 一致；不认识的系统当作未知。
enum Platform: String {
    case windows, macos, android, ios, linux
    var label: String {
        switch self { case .windows: "Windows"; case .macos: "Mac"; case .android: "Android"; case .ios: "iOS"; case .linux: "Linux" }
    }
    /// 只能控制别人，界面不提供连接入口。
    var controllerOnly: Bool { self == .android || self == .ios }
}

struct Device: Identifiable, Equatable {
    let id: String
    let name: String
    var platform: Platform?
    /// 对方能传文件。
    var files = false
    var controllerOnly: Bool { platform?.controllerOnly == true }
}

struct Host: Identifiable, Equatable {
    let id: String
    let name: String
    let addr: String
    let platform: Platform?
}

struct LastLink: Equatable {
    var route: String
    var rtt: Double?
    var rounds: Int
}

struct Target: Equatable {
    enum Kind: Equatable {
        case device(String)
        case lan(addr: String, expected: String?)
        case code(String)
    }
    let name: String
    let kind: Kind

    var device: String? {
        switch kind { case .device(let id): id; case .lan(_, let expected): expected; case .code: nil }
    }
    var manual: Bool { if case .lan(_, nil) = kind { true } else { false } }
    var json: [String: Any] {
        switch kind {
        case .device(let id): ["kind": "device", "device": id]
        case .lan(let addr, let expected): ["kind": "lan", "addr": addr, "expected": expected ?? NSNull()]
        case .code(let code): ["kind": "temp", "code": code]
        }
    }
}

/// 界面上只显示这几种，分组、文字和颜色与桌面端的 `peerlink::presence::StatusGroup` 一致。
enum StatusGroup: Int {
    case connected, online, busy, connecting, checking, offline, needsPairing
    var label: String {
        switch self {
        case .connected: "已连接"
        case .online: "在线"
        case .busy: "忙碌"
        case .connecting: "连接中"
        case .checking: "检测中"
        case .offline: "离线"
        case .needsPairing: "需重新配对"
        }
    }
    var reachable: Bool { self == .connected || self == .online || self == .busy }
    var color: Color {
        switch self {
        case .connected, .online: .success
        case .offline: .secondary
        default: .warning
        }
    }
}

/// 名字与 `peerlink::presence::DeviceStatus` 一致。只作提示，不拦连接。
enum DevicePresence: String {
    case unknown, checking, available, busy, testing, unsupported, retrying, unreachable, connecting, connected, reconnecting, revoked
    case notPaired = "not_paired"
    case controllerOnly = "controller_only"
    case localUnavailable = "local_unavailable"

    var group: StatusGroup {
        switch self {
        case .checking, .retrying: .checking
        case .available, .controllerOnly: .online
        case .busy, .testing: .busy
        case .notPaired, .revoked: .needsPairing
        case .connecting, .reconnecting: .connecting
        case .connected: .connected
        case .unknown, .unsupported, .localUnavailable, .unreachable: .offline
        }
    }

    var detail: String? {
        switch self {
        case .unknown: "还没有查到对方的状态，仍可以尝试连接。"
        case .busy: "对方正被其他设备控制，暂时接不下新的连接。"
        case .testing: "对方正在进行网络测试，测完才能连接。"
        case .notPaired: "对方没有本机的配对记录。重装或更换设备身份后也可能出现这种情况。"
        case .revoked: "对方已取消与本机的配对。本机的设备记录和连接预设已保留。"
        case .controllerOnly: "对方只能用来控制别的电脑，不能被连接。"
        case .unsupported: "对方版本较旧，查不到状态，仍可以尝试连接。"
        case .localUnavailable: "本机还没连上信令服务，暂时查不到对方的状态。同一局域网内仍可以连接。"
        case .retrying: "刚才没有回应，正在再查一次。"
        case .unreachable: "对方没有回应，可能已关机、断网或没有打开 GG远程。"
        case .reconnecting: "网络中断，正在恢复连接。"
        case .checking, .available, .connecting, .connected: nil
        }
    }

    var label: String { group.label }
    var pairingNotice: String? { group == .needsPairing ? detail : nil }
}
