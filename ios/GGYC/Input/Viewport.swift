import CoreGraphics

/// 画面在屏幕上的位置和缩放，长度单位都是点。
struct Viewport: Equatable {
    var screen = CGSize(width: 1, height: 1)
    var video = CGSize(width: 1920, height: 1080)
    var mode = ScaleMode.fit
    /// 每点多少像素，“原始 1:1”按像素对齐时用。
    var pixels: CGFloat = 1
    /// 横屏打开键盘时画面不能缩得比这更窄，文字才看得清。
    var minimumWidth: CGFloat = 0
    var zoom: CGFloat = 1
    var pan = CGPoint.zero

    private var scale: CGFloat {
        let wide = screen.width / video.width, tall = screen.height / video.height
        let base = switch mode {
        case .fit: max(minimumWidth / video.width, min(wide, tall))
        case .fill: max(wide, tall)
        case .native: 1 / pixels
        }
        return zoom * base
    }
    var width: CGFloat { video.width * scale }
    var height: CGFloat { video.height * scale }
    var left: CGFloat { (screen.width - width) / 2 + pan.x }
    var top: CGFloat { (screen.height - height) / 2 + pan.y }
    var frame: CGRect { CGRect(x: left, y: top, width: width, height: height) }
    var cropped: Bool { width > screen.width + 1 || height > screen.height + 1 }

    func resetZoom(_ mode: ScaleMode? = nil) -> Viewport {
        var next = self
        next.mode = mode ?? self.mode
        next.zoom = 1
        next.pan = .zero
        return next
    }

    func bounded() -> Viewport {
        let dx = max(0, (width - screen.width) / 2), dy = max(0, (height - screen.height) / 2)
        var next = self
        next.pan = CGPoint(x: min(dx, max(-dx, pan.x)), y: min(dy, max(-dy, pan.y)))
        return next
    }

    func transform(factor: CGFloat, center: CGPoint, by move: CGPoint) -> Viewport {
        var next = self
        next.zoom = min(4, max(1, zoom * factor))
        let ratio = next.zoom / zoom
        next.pan = CGPoint(
            x: pan.x * ratio + (center.x - screen.width / 2) * (1 - ratio) + move.x,
            y: pan.y * ratio + (center.y - screen.height / 2) * (1 - ratio) + move.y)
        return next.bounded()
    }

    /// 把指针（0 到 1 的相对位置）放到屏幕中间。
    func focus(_ x: CGFloat, _ y: CGFloat) -> Viewport {
        var next = self
        next.pan = CGPoint(x: (0.5 - x) * width, y: (0.5 - y) * height)
        return next.bounded()
    }

    /// 指针快出屏幕时跟着平移。
    func reveal(_ x: CGFloat, _ y: CGFloat) -> Viewport {
        func shift(_ position: CGFloat, _ size: CGFloat) -> CGFloat {
            min(size * 0.92, max(size * 0.08, position)) - position
        }
        var next = self
        next.pan.x += shift(left + x * width, screen.width)
        next.pan.y += shift(top + y * height, screen.height)
        return next.bounded()
    }
}
