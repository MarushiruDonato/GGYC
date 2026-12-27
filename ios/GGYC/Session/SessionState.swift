import CoreGraphics
import UIKit

enum Phase {
    case connecting, playing, recovering, reconnecting, failed, ended
    var title: String {
        switch self {
        case .connecting: "连接中"
        case .playing: "会话中"
        case .recovering: "恢复画面中"
        case .reconnecting: "重新连接中"
        case .failed: "连接失败"
        case .ended: "被对方断开"
        }
    }
}

struct RemoteCursor: Equatable {
    let image: CGImage
    let hot: CGPoint
    /// 光标宽度占画面宽度的比例。
    let widthRatio: CGFloat

    init?(_ e: JSON) {
        let width = e.int("w"), height = e.int("h")
        guard width > 0, height > 0, let rgba = Data(base64Encoded: e.text("rgba")), rgba.count == width * height * 4,
              let provider = CGDataProvider(data: rgba as CFData),
              let image = CGImage(
                width: width, height: height, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: width * 4,
                space: CGColorSpace(name: CGColorSpace.sRGB)!,
                bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.last.rawValue), provider: provider, decode: nil,
                shouldInterpolate: true, intent: .defaultIntent) else { return nil }
        self.image = image
        hot = CGPoint(x: e.int("x"), y: e.int("y"))
        widthRatio = CGFloat(width * e.int("scale", 100)) / 100 / CGFloat(max(1, e.int("source")))
    }
}

struct SessionState {
    let target: Target
    var preset: Preset
    var mode: ControlMode
    var phase = Phase.connecting
    var step = 0
    var message = "正在联系对方…"
    var id: Int64 = 0
    var retry = 0
    var route = ""
    var rounds = 0
    var warning = ""
    var size = CGSize(width: 1920, height: 1080)
    var hud: JSON?
    var cursor: RemoteCursor?
    var cursorVisible = true
    /// 对方能传文件。
    var files = false

    var connected: Bool { phase == .playing }
    var terminal: Bool { phase == .failed || phase == .ended }
    var linked: Bool { !terminal && !route.isEmpty }

    func nextRetry(verified: Bool, streamed: Bool) -> Int? {
        !terminal && verified && streamed && retry < 3 ? retry + 1 : nil
    }

    var presence: DevicePresence? {
        switch phase {
        case .playing: .connected
        case .recovering, .reconnecting: .reconnecting
        case .connecting: .connecting
        case .failed, .ended: nil
        }
    }
}

enum SessionPanel { case none, toolbar, keys, keyboard, quality, mode, disconnect, monitors }
