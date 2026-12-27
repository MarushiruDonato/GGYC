import SwiftUI
import UIKit

extension UIColor {
    nonisolated convenience init(hex: UInt32) {
        self.init(red: CGFloat(hex >> 16 & 255) / 255, green: CGFloat(hex >> 8 & 255) / 255, blue: CGFloat(hex & 255) / 255, alpha: 1)
    }
}

extension Color {
    init(_ light: UInt32, dark: UInt32) {
        // SwiftUI 会在自己的渲染线程上调用这个闭包，不能要求主线程
        self.init(uiColor: UIColor { @Sendable in UIColor(hex: $0.userInterfaceStyle == .dark ? dark : light) })
    }
    static let brandCyan = Color(0x22D3EE, dark: 0x22D3EE)
    static let brandViolet = Color(0x8B5CF6, dark: 0x8B5CF6)
    static let success = Color(0x047857, dark: 0x34D399)
    static let warning = Color(0xB45309, dark: 0xFBBF24)
    static let danger = Color(0xE11D48, dark: 0xFB7185)
    static let violetText = Color(0x7C3AED, dark: 0xA78BFA)
}

/// 像素风的双 g 标志。
struct PixelLogo: View {
    var size: CGFloat = 28
    private static let rows = ["01111", "10001", "10001", "10001", "01111", "00001", "00011", "11110"]

    var body: some View {
        Canvas { context, area in
            let cell = area.width / 13
            for (y, row) in Self.rows.enumerated() {
                for (x, bit) in row.enumerated() where bit == "1" {
                    let side = CGSize(width: cell + 0.2, height: cell + 0.2)
                    context.fill(Path(CGRect(origin: CGPoint(x: CGFloat(x + 1) * cell, y: CGFloat(y + 2) * cell), size: side)), with: .color(.brandCyan))
                    context.fill(Path(CGRect(origin: CGPoint(x: CGFloat(x + 7) * cell, y: CGFloat(y + 3) * cell), size: side)), with: .color(.brandViolet))
                }
            }
        }
        .frame(width: size, height: size)
        .accessibilityHidden(true)
    }
}

/// 标题下的双色短线。
struct Accent: View {
    var body: some View {
        HStack(spacing: 2) {
            Rectangle().fill(Color.brandCyan).frame(width: 14)
            Rectangle().fill(Color.brandCyan.opacity(0.6)).frame(width: 5)
            Rectangle().fill(Color.brandViolet.opacity(0.5)).frame(width: 3)
            Rectangle().fill(Color.brandViolet).frame(width: 10)
        }
        .frame(height: 3)
        .accessibilityHidden(true)
    }
}

struct Signal: View {
    let rtt: Double?

    private var bars: Int {
        guard let rtt else { return 0 }
        return rtt < 20 ? 4 : rtt < 50 ? 3 : rtt < 120 ? 2 : 1
    }

    var body: some View {
        HStack(alignment: .bottom, spacing: 2) {
            ForEach(1..<5) { i in
                RoundedRectangle(cornerRadius: 1)
                    .fill(i <= bars ? (bars >= 3 ? Color.success : .warning) : Color(.systemFill))
                    .frame(width: 3, height: CGFloat(i) * 3.5)
            }
        }
        .accessibilityHidden(true)
    }
}

struct Tag: View {
    let text: String
    let color: Color

    var body: some View {
        Text(text).font(.caption2.weight(.semibold)).foregroundStyle(color)
            .padding(.horizontal, 7).padding(.vertical, 3)
            .background(color.opacity(0.12), in: .capsule)
    }
}

struct Note: View {
    let text: String
    var color: Color = .secondary
    var symbol = "info.circle"

    var body: some View {
        Label(text, systemImage: symbol).font(.footnote).foregroundStyle(color)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// 连接和测速的分步进度。
struct Steps: View {
    let titles: [String]
    let step: Int
    var finished = false

    var body: some View {
        HStack(alignment: .top, spacing: 4) {
            ForEach(Array(titles.enumerated()), id: \.offset) { i, title in
                let done = i < step || finished, active = i == step && !finished
                VStack(spacing: 6) {
                    Capsule().fill(done ? Color.success : active ? .accentColor : Color(.systemFill)).frame(height: 4)
                    Text(title).font(.caption2.weight(.semibold))
                        .foregroundStyle(done ? Color.success : active ? .accentColor : .secondary)
                }
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("第 \(step + 1) 步，共 \(titles.count) 步，\(titles[min(step, titles.count - 1)])")
    }
}

/// 带标题的分段选择。
struct Picking<T: Hashable>: View {
    let title: String
    let values: [T]
    @Binding var value: T
    let label: (T) -> String

    var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            Text(title).font(.footnote).foregroundStyle(.secondary)
            Picker(title, selection: $value) {
                ForEach(values, id: \.self) { Text(label($0)).tag($0) }
            }
            .pickerStyle(.segmented).labelsHidden()
        }
        .padding(.vertical, 2)
    }
}

extension Picking where T: Choice {
    init(_ title: String, _ value: Binding<T>, in values: [T] = T.allCases) {
        self.init(title: title, values: values, value: value, label: \.title)
    }
}

struct Toast: View {
    let text: String?

    var body: some View {
        ZStack {
            if let text {
                Text(text).font(.subheadline.weight(.medium)).multilineTextAlignment(.center)
                    .padding(.horizontal, 18).padding(.vertical, 11)
                    .glassEffect(.regular, in: .capsule)
                    .padding(.horizontal, 24)
                    .transition(.move(edge: .top).combined(with: .opacity))
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
        .padding(.top, 8)
        .animation(.snappy, value: text)
        .allowsHitTesting(false)
    }
}
