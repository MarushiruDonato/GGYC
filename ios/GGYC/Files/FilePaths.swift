import Foundation

enum Side: String, CaseIterable, Hashable {
    case remote, local
    var other: Side { self == .remote ? .local : .remote }
}

nonisolated struct Place: Hashable {
    let label: String
    let path: String
}

/// 面包屑的一段：显示的字和点了跳到哪。
struct Crumb: Hashable {
    let label: String
    let path: String
}

/// 一侧的路径写法。根的上级是空。
protocol PathStyle {
    func normalize(_ raw: String) -> String
    func join(_ dir: String, _ name: String) -> String
    func crumbs(_ path: String) -> [Crumb]
    func same(_ a: String, _ b: String) -> Bool
    func parent(_ path: String) -> String?
    func separator(in path: String) -> Character
}

extension PathStyle {
    /// `from` 变成 `to` 以后，它自己和里面的路径变成什么。不相干的路径返回空。
    func relocate(_ path: String, from: String, to: String) -> String? {
        if same(path, from) { return to }
        let head = String(path.prefix(from.count)), rest = path.dropFirst(from.count)
        return rest.first == separator(in: from) && same(head, from) ? to + rest : nil
    }

    func leaf(_ path: String) -> String { crumbs(path).last?.label ?? "" }
}

private func pieces(_ text: String, _ separator: Character) -> [String] {
    text.split(separator: separator).map(String.init)
}

/// 被控电脑的路径。Windows 上空字符串表示“此电脑”，以 `/` 开头的是 Mac。规则与桌面端一致。
struct RemotePaths: PathStyle {
    static let computer = "此电脑"

    private func unix(_ path: String) -> Bool { path.hasPrefix("/") }
    func separator(in path: String) -> Character { unix(path) ? "/" : "\\" }

    func normalize(_ raw: String) -> String {
        let text = raw.trimmingCharacters(in: .whitespacesAndNewlines).trimmingCharacters(in: ["\""])
        if text == Self.computer { return "" }
        if unix(text) { return "/" + pieces(text, "/").joined(separator: "/") }
        let windows = text.replacing("/", with: "\\"), parts = pieces(windows, "\\")
        if windows.hasPrefix("\\\\"), !parts.isEmpty { return "\\\\" + parts.joined(separator: "\\") }
        if parts.count == 1, parts[0].count == 2, parts[0].hasSuffix(":") { return parts[0].uppercased() + "\\" }
        return parts.joined(separator: "\\")
    }

    func join(_ dir: String, _ name: String) -> String {
        let mark = String(separator(in: dir))
        return dir.isEmpty ? name : dir.hasSuffix(mark) ? dir + name : dir + mark + name
    }

    func crumbs(_ path: String) -> [Crumb] {
        if path.isEmpty { return [Crumb(label: Self.computer, path: "")] }
        var parts = pieces(path, separator(in: path)), all: [Crumb] = []
        if unix(path) {
            all = [Crumb(label: "/", path: "/")]
        } else if path.hasPrefix("\\\\") {
            // 网络路径的根是“服务器\共享”，只有服务器名不能浏览
            let root = "\\\\" + parts.prefix(2).joined(separator: "\\")
            all = [Crumb(label: root, path: root)]
            parts.removeFirst(min(2, parts.count))
        } else if !parts.isEmpty {
            let drive = parts.removeFirst()
            all = [Crumb(label: drive, path: drive + "\\")]
        }
        for part in parts { all.append(Crumb(label: part, path: join(all.last?.path ?? "", part))) }
        return all
    }

    func same(_ a: String, _ b: String) -> Bool {
        unix(a) || unix(b) ? a == b : a.lowercased() == b.lowercased()
    }

    func parent(_ path: String) -> String? {
        if path.isEmpty || path == "/" { return nil }
        return crumbs(path).dropLast().last?.path ?? (unix(path) ? nil : "")
    }

    func isDrive(_ path: String) -> Bool { path.count == 3 && path.first?.isLetter == true && path.hasSuffix(":\\") }
}

/// 本机的路径。`roots` 是能浏览的几个文件夹，上级到它为止。
struct LocalPaths: PathStyle {
    let roots: [Place]

    func separator(in path: String) -> Character { "/" }

    private func root(_ path: String) -> Place? {
        roots.filter { path == $0.path || path.hasPrefix($0.path + "/") }.max { $0.path.count < $1.path.count }
    }

    func normalize(_ raw: String) -> String {
        let text = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if let root = roots.first(where: { $0.label == text }) { return root.path }
        let parts = pieces(text, "/")
        return text.hasPrefix("/") ? "/" + parts.joined(separator: "/")
            : ((roots.first.map { [$0.path] } ?? []) + parts).joined(separator: "/")
    }

    func join(_ dir: String, _ name: String) -> String { dir.hasSuffix("/") ? dir + name : dir + "/" + name }

    func crumbs(_ path: String) -> [Crumb] {
        let root = root(path)
        var all = [Crumb(label: root?.label ?? "/", path: root?.path ?? "/")]
        for part in pieces(String(path.dropFirst(root?.path.count ?? 0)), "/") {
            all.append(Crumb(label: part, path: join(all.last?.path ?? "/", part)))
        }
        return all
    }

    func same(_ a: String, _ b: String) -> Bool { a == b }
    func parent(_ path: String) -> String? { crumbs(path).dropLast().last?.path }
}
