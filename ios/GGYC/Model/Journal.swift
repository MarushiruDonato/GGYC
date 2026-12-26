import Network
import Observation
import os
import UIKit

/// 本次运行的状态记录、轻提示和网络状态，各页面共用。
@Observable
final class Journal {
    private(set) var toastText: String?
    /// 每次换网络加一，用来丢弃旧网络上的检测结果。
    private(set) var generation = 0
    private(set) var networkLabel = "未联网"
    @ObservationIgnored private var log: [String] = []
    @ObservationIgnored private let system = Logger(subsystem: "io.ggyc", category: "app")
    @ObservationIgnored private var hide: Task<Void, Never>?
    @ObservationIgnored private let monitor = NWPathMonitor()
    @ObservationIgnored private var signature: String?
    @ObservationIgnored var networkChanged: () -> Void = {}

    static let logs = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0].appending(path: "Logs")

    init() {
        monitor.pathUpdateHandler = { [weak self] path in
            let label = if path.status != .satisfied { "未联网" }
                else if path.usesInterfaceType(.wifi) { "Wi-Fi" }
                else if path.usesInterfaceType(.cellular) { "移动数据" }
                else if path.usesInterfaceType(.wiredEthernet) { "以太网" }
                else { "其他网络" }
            let signature = ([label] + path.availableInterfaces.map(\.name) + path.gateways.map { "\($0)" }).joined(separator: ",")
            Task { @MainActor in self?.update(label, signature) }
        }
        monitor.start(queue: .global(qos: .utility))
    }

    private func update(_ label: String, _ signature: String) {
        let first = self.signature == nil
        guard self.signature != signature else { return }
        self.signature = signature
        networkLabel = label
        if first { return }
        generation += 1
        networkChanged()
    }

    /// 仅记录本次进程的状态变化，不记录短码、设备标识、地址、按键或画面。
    func record(_ event: String) {
        system.notice("\(event, privacy: .public)")
        if log.count >= 120 { log.removeFirst() }
        log.append(Date.now.formatted(date: .omitted, time: .standard) + "  " + event)
    }

    func toast(_ text: String) {
        toastText = text
        UIAccessibility.post(notification: .announcement, argument: text)
        hide?.cancel()
        hide = Task {
            try? await Task.sleep(for: .seconds(2.6))
            if !Task.isCancelled { toastText = nil }
        }
    }

    func copy(_ text: String, sensitive: Bool = false) {
        if sensitive {
            // 不同步到其他设备，十分钟后自动清除
            UIPasteboard.general.setItems(
                [["public.utf8-plain-text": text]], options: [.localOnly: true, .expirationDate: Date.now.addingTimeInterval(600)])
        } else {
            UIPasteboard.general.string = text
        }
        toast("已复制")
    }

    static var version: String { Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "" }

    var exportText: String {
        (["GG远程 \(Self.version) · iOS \(UIDevice.current.systemVersion) · \(networkLabel)",
          "视频解码格式  \(VideoDecoder.supported.joined(separator: ", "))"] + log).joined(separator: "\n")
    }
}

/// iPhone 上会话默认横屏，其余页面跟随设备。iPad 不限制。
enum Orientation {
    private(set) static var mask: UIInterfaceOrientationMask?

    static func lock(_ orientation: UIInterfaceOrientationMask?) {
        guard UIDevice.current.userInterfaceIdiom == .phone else { return }
        mask = orientation
        for case let scene as UIWindowScene in UIApplication.shared.connectedScenes {
            for window in scene.windows { window.rootViewController?.setNeedsUpdateOfSupportedInterfaceOrientations() }
            if let orientation { scene.requestGeometryUpdate(.iOS(interfaceOrientations: orientation)) { _ in } }
        }
    }
}
