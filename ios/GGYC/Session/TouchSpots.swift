import UIKit

/// 直触时画在手指下的圆片，代替鼠标光标。按下淡入并跟着手指走，松手后微微放大再淡出。
/// 长按生效后外圈变成青色：这时松手是右键，移动是拖拽。
final class TouchSpots {
    private static let radius: CGFloat = 15
    private static let fadeIn = 0.09, fadeOut = 0.28
    private let parent: CALayer
    private var spots: [UITouch: CAShapeLayer] = [:]

    init(on parent: CALayer) { self.parent = parent }

    private func still(_ change: () -> Void) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        change()
        CATransaction.commit()
    }

    private func style(_ spot: CAShapeLayer, held: Bool) {
        spot.lineWidth = held ? 3 : 1.5
        // 白色页面上靠这圈边看清
        spot.strokeColor = held ? UIColor(hex: 0x22D3EE).cgColor : UIColor.black.withAlphaComponent(0.28).cgColor
        spot.setAffineTransform(held ? CGAffineTransform(scaleX: 1.15, y: 1.15) : .identity)
    }

    func began(_ touch: UITouch, at point: CGPoint) {
        // 只剩一根手指时才有长按和拖拽
        still { spots.values.forEach { style($0, held: false) } }
        let spot = CAShapeLayer(), r = Self.radius
        spot.path = CGPath(ellipseIn: CGRect(x: -r, y: -r, width: 2 * r, height: 2 * r), transform: nil)
        spot.fillColor = UIColor.white.withAlphaComponent(0.5).cgColor
        still {
            style(spot, held: false)
            spot.position = point
            parent.addSublayer(spot)
        }
        let show = CABasicAnimation(keyPath: "opacity")
        show.fromValue = 0
        show.duration = Self.fadeIn
        spot.add(show, forKey: "show")
        spots[touch] = spot
    }

    func moved(_ touch: UITouch, to point: CGPoint) {
        still { spots[touch]?.position = point }
    }

    func hold() { still { spots.values.forEach { style($0, held: true) } } }

    func ended(_ touch: UITouch) {
        guard let spot = spots.removeValue(forKey: touch) else { return }
        CATransaction.begin()
        CATransaction.setAnimationDuration(Self.fadeOut)
        CATransaction.setAnimationTimingFunction(CAMediaTimingFunction(name: .linear))
        CATransaction.setCompletionBlock { MainActor.assumeIsolated { spot.removeFromSuperlayer() } }
        let scale = spot.affineTransform().a + 0.25
        spot.setAffineTransform(CGAffineTransform(scaleX: scale, y: scale))
        spot.opacity = 0
        CATransaction.commit()
    }

    func endAll() { spots.keys.forEach(ended) }
}
