import SwiftUI
import UIKit

/// 视频图层和远端光标。位置直接写到图层上，指针移动时不用重新计算整个界面。
final class StageLayerView: UIView {
    private let router: InputRouter
    private let video: CALayer
    private let pointer = CALayer()
    private let arrow = CAShapeLayer()
    var cursor: RemoteCursor? { didSet { if cursor != oldValue { applyCursor() } } }
    var showsCursor = false { didSet { if showsCursor != oldValue { setNeedsLayout() } } }

    init(router: InputRouter, video: CALayer) {
        self.router = router
        self.video = video
        super.init(frame: .zero)
        clipsToBounds = true
        isUserInteractionEnabled = false
        backgroundColor = .black
        layer.addSublayer(video)
        pointer.magnificationFilter = .linear
        layer.addSublayer(pointer)
        let path = CGMutablePath()
        path.addLines(between: [.zero, CGPoint(x: 1, y: 17), CGPoint(x: 6, y: 12), CGPoint(x: 13, y: 11)])
        path.closeSubpath()
        arrow.path = path
        arrow.fillColor = UIColor.white.cgColor
        arrow.strokeColor = UIColor.black.cgColor
        arrow.lineWidth = 1.2
        layer.addSublayer(arrow)
        router.moved = { [weak self] in self?.setNeedsLayout() }
    }

    required init?(coder: NSCoder) { fatalError() }

    private func applyCursor() {
        pointer.contents = cursor?.image
        setNeedsLayout()
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        let view = router.view
        let tip = CGPoint(x: view.left + router.x * view.width, y: view.top + router.y * view.height)
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        video.frame = view.frame
        pointer.isHidden = !showsCursor || cursor == nil
        arrow.isHidden = !showsCursor || cursor != nil
        arrow.position = tip
        if let cursor {
            let width = min(70, max(12, cursor.widthRatio * view.width))
            let scale = width / CGFloat(cursor.image.width)
            pointer.frame = CGRect(
                x: tip.x - cursor.hot.x * scale, y: tip.y - cursor.hot.y * scale,
                width: width, height: CGFloat(cursor.image.height) * scale)
        }
        CATransaction.commit()
    }
}

struct StageView: UIViewRepresentable {
    let router: InputRouter
    let output: VideoOutput
    let cursor: RemoteCursor?
    let showsCursor: Bool

    func makeUIView(context: Context) -> StageLayerView { StageLayerView(router: router, video: output.layer) }
    func updateUIView(_ view: StageLayerView, context: Context) {
        view.cursor = cursor
        view.showsCursor = showsCursor
    }
}
