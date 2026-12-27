import SwiftUI
import Testing
import UIKit

struct ThemeTests {
    /// SwiftUI 会在自己的渲染线程上取颜色，闭包要求主线程的话应用会闪退。
    @Test func colorsResolveOffTheMainThread() async {
        let color = UIColor(Color.brandCyan)
        let red = await withCheckedContinuation { done in
            DispatchQueue.global().async {
                var red: CGFloat = 0
                color.resolvedColor(with: UITraitCollection(userInterfaceStyle: .dark)).getRed(&red, green: nil, blue: nil, alpha: nil)
                done.resume(returning: red)
            }
        }
        #expect(abs(red - 0x22 / 255.0) < 0.01)
    }
}
