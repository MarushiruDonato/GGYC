import Foundation

// 文件传输里不依赖界面的部分：条目、排序筛选、格式化、队列概要。

struct FileItem: Hashable, Identifiable {
    var name: String
    var dir = false
    var size: Int64 = 0
    /// Unix 毫秒。
    var mtime: Int64 = 0
    /// 隐藏项，颜色淡一些。
    var dim = false
    /// 只读的文件夹，不能往里传。
    var locked = false
    /// “此电脑”里的盘符有自己的路径，其余由所在目录拼出来。
    var path: String?

    var id: String { name }
    var kind: FileKind { dir ? .folder : FileKind(name: name) }

    /// 改名时默认选中的部分，不含扩展名。
    var stem: String {
        guard !dir, let dot = name.lastIndex(of: "."), dot > name.startIndex else { return name }
        return String(name[..<dot])
    }
}

struct Folder: Equatable {
    var items: [FileItem] = []
    /// 能不能往里放文件、放文件夹。
    var files = true
    var folders = true
    var locked: Bool { !files && !folders }

    init(items: [FileItem] = [], files: Bool = true, folders: Bool = true) {
        (self.items, self.files, self.folders) = (items, files, folders)
    }

    init(_ json: JSON) {
        items = json.objects("entries").map {
            FileItem(name: $0.text("name"), dir: $0.bool("dir"), size: $0.long("size"), mtime: $0.long("mtime"),
                     dim: $0.bool("dim"), locked: $0.bool("locked"))
        }
        files = json.bool("files", true)
        folders = json.bool("folders", true)
    }

    /// 改名和删除要求所在文件夹和选中的文件夹都能写。
    func editable(_ chosen: [FileItem]) -> Bool {
        !locked && !chosen.isEmpty && chosen.allSatisfy { !$0.locked && $0.path == nil }
    }
}

/// 复制下来等着粘贴的内容。
struct Clip: Equatable {
    let side: Side
    var dir: String
    var items: [FileItem]
}

/// 一批复制或删除的结果，某一项失败不影响其余的。
struct Outcome {
    let done: Int
    let failed: Int
    let reason: String

    init(done: Int, failed: Int, reason: String = "") { (self.done, self.failed, self.reason) = (done, failed, reason) }
    init(_ json: JSON) { self.init(done: json.int("done"), failed: json.int("failed"), reason: json.text("reason")) }

    func report(_ verb: String, _ first: String) -> String {
        if failed == 0 { return "已\(verb)" + (done == 1 ? "：\(first)" : " \(done) 项") }
        return done + failed == 1 ? reason : "\(failed) 项没能\(verb)（\(reason)），其余 \(done) 项已完成"
    }
}

enum SortKey: String, CaseIterable {
    case name, modified, size
    var title: String { switch self { case .name: "名称"; case .modified: "日期"; case .size: "大小" } }
}

struct FileSort: Equatable {
    var key = SortKey.name
    var ascending = true

    /// 同一项换方向。换到另一项时名称从头排，日期和大小先看最新、最大的。
    func pick(_ column: SortKey) -> FileSort {
        column == key ? FileSort(key: key, ascending: !ascending) : FileSort(key: column, ascending: column == .name)
    }
}

extension [FileItem] {
    /// 要显示的条目。文件夹始终在前，排序方向只影响同类之间。
    func arranged(filter: String, sort: FileSort) -> [FileItem] {
        let wanted = filter.trimmingCharacters(in: .whitespaces).lowercased()
        return map { (item: $0, name: $0.name.lowercased()) }
            .filter { wanted.isEmpty || $0.name.contains(wanted) }
            .sorted { a, b in
                if a.item.dir != b.item.dir { return a.item.dir }
                let (x, y) = sort.ascending ? (a, b) : (b, a)
                switch sort.key {
                case .modified where x.item.mtime != y.item.mtime: return x.item.mtime < y.item.mtime
                case .size where x.item.size != y.item.size: return x.item.size < y.item.size
                default: return x.name < y.name
                }
            }
            .map(\.item)
    }
}

private nonisolated let forbidden = Set<Character>("\\/:*?\"<>|")
private nonisolated func unusable(_ c: Character) -> Bool { forbidden.contains(c) || c < " " }

func nameProblem(_ name: String) -> String? {
    if name.trimmingCharacters(in: .whitespaces).isEmpty { return "名称不能为空" }
    return name.contains(where: unusable) ? "名称不能包含 \\ / : * ? \" < > |" : nil
}

/// 选择器给的名字可能带电脑上不能用的字符。
nonisolated func portableName(_ name: String?) -> String {
    var clean = String((name ?? "").map { unusable($0) ? "_" : $0 })
    while clean.last == "." || clean.last == " " { clean.removeLast() }
    return clean.trimmingCharacters(in: .whitespaces).isEmpty ? "文件" : clean
}

extension Int64 {
    var sizeText: String {
        func at(_ unit: Int64, _ digits: Int) -> String { String(format: "%.\(digits)f", Double(self) / Double(unit)) }
        if self < 1 << 10 { return "\(self) B" }
        if self < 1 << 20 { return at(1 << 10, 1) + " KB" }
        if self < 100 << 20 { return at(1 << 20, 2) + " MB" }
        if self < 1 << 30 { return at(1 << 20, 1) + " MB" }
        return at(1 << 30, 2) + " GB"
    }

    private static let thisYear = time("MM/dd HH:mm"), earlier = time("yyyy/MM/dd")
    private static func time(_ pattern: String) -> DateFormatter {
        let format = DateFormatter()
        format.locale = Locale(identifier: "en_US_POSIX")
        format.dateFormat = pattern
        return format
    }

    /// 今年的写到分钟，更早的只写日期。
    func fileTime(now: Date = .now) -> String {
        guard self > 0 else { return "—" }
        let date = Date(timeIntervalSince1970: Double(self) / 1000)
        let same = Calendar.current.component(.year, from: date) == Calendar.current.component(.year, from: now)
        return (same ? Self.thisYear : Self.earlier).string(from: date)
    }

    var remainingText: String {
        let s = Swift.max(1, self)
        if s < 60 { return "剩余 \(s) 秒" }
        return s < 3600 ? "剩余 \(s / 60) 分 \(s % 60) 秒" : "剩余 \(s / 3600) 小时 \(s % 3600 / 60) 分"
    }
}

enum FileKind {
    case folder, image, video, audio, pdf, text, archive, app, other

    init(name: String) {
        let ext = name.contains(".") ? name.split(separator: ".", omittingEmptySubsequences: false).last?.lowercased() ?? "" : ""
        self = switch ext {
        case "jpg", "jpeg", "png", "gif", "webp", "bmp", "heic", "heif", "avif", "svg", "raw", "dng": .image
        case "mp4", "mkv", "mov", "avi", "webm", "m4v", "wmv", "flv", "3gp": .video
        case "mp3", "flac", "wav", "m4a", "aac", "ogg", "opus", "wma": .audio
        case "pdf": .pdf
        case "txt", "md", "csv", "json", "xml", "log", "ini", "yaml", "yml", "toml", "html",
             "doc", "docx", "xls", "xlsx", "ppt", "pptx": .text
        case "zip", "7z", "rar", "gz", "tar", "xz", "bz2", "zst": .archive
        case "exe", "msi", "apk", "bat", "ps1", "dll", "dmg", "pkg", "ipa": .app
        default: .other
        }
    }
}

enum TaskPhase: String {
    case waiting, preparing, checking, running, paused, interrupted, failed, done, cancelled

    var active: Bool { self == .preparing || self == .checking || self == .running }
    /// 正在传或在排队，离开页面会被中断。
    var pausable: Bool { active || self == .waiting }
    var resumable: Bool { self == .paused || self == .interrupted || self == .failed }
    var finished: Bool { self == .done || self == .cancelled }
}

struct TransferTask: Identifiable, Equatable {
    let id: Int64
    let upload: Bool
    let name: String
    let dir: Bool
    let phase: TaskPhase
    let dest: String
    let local: String?
    let reason: String
    let done: Int64
    let total: Int64
    let fraction: Double
    let filesDone: Int
    let filesTotal: Int
    let speed: Int64
    let remaining: Int64?
    let restarted: Bool
    /// 以前打开时留下的记录。
    let past: Bool

    init(_ json: JSON) {
        id = json.long("id")
        upload = json.bool("upload")
        name = json.text("name")
        dir = json.bool("dir")
        phase = TaskPhase(rawValue: json.text("state")) ?? .waiting
        dest = json.text("dest")
        local = json.has("local") ? json.text("local") : nil
        reason = json.has("reason") ? json.text("reason") : ""
        done = json.long("done")
        total = json.long("total")
        fraction = json.number("fraction") ?? 0
        filesDone = json.int("files_done")
        filesTotal = json.int("files_total")
        speed = json.long("speed")
        remaining = json.has("remaining") ? json.long("remaining") : nil
        restarted = json.bool("restarted")
        past = json.bool("past")
    }

    var kind: FileKind { dir ? .folder : FileKind(name: name) }

    var status: String {
        let text = switch phase {
        case .waiting: "等待中"
        case .preparing: "正在准备"
        case .checking: "正在核对已传部分"
        case .running: ["\(speed.sizeText)/s", remaining?.remainingText].compactMap(\.self).joined(separator: " · ")
        case .paused: "已暂停"
        case .interrupted: "连接中断"
        case .failed: reason.isEmpty ? "传输失败" : reason
        case .done: upload ? "已发送" : "已接收"
        case .cancelled: "已取消"
        }
        return text + (restarted && !phase.finished ? " · 已重新开始" : "")
    }
}

struct FileStamp: Equatable {
    let size: Int64
    let mtime: Int64
    init(_ json: JSON?) { (size, mtime) = (json?.long("size") ?? 0, json?.long("mtime") ?? 0) }
}

/// 等用户决定的同名文件。
struct Conflict: Identifiable, Equatable {
    let id: Int64
    let upload: Bool
    let rel: String
    let source: FileStamp
    let existing: FileStamp

    init(_ json: JSON) {
        id = json.long("id")
        upload = json.bool("upload")
        rel = json.text("rel")
        source = FileStamp(json.object("source"))
        existing = FileStamp(json.object("existing"))
    }
}

enum QueueTone { case active, broken, paused, done, idle }

struct TransferQueue: Equatable {
    var tasks: [TransferTask] = []
    var conflict: Conflict?
    var up: Int64 = 0
    var down: Int64 = 0
    var fraction = 0.0

    init() {}
    init(_ json: JSON) {
        tasks = json.objects("tasks").map(TransferTask.init)
        conflict = json.object("conflict").map(Conflict.init)
        up = json.long("up")
        down = json.long("down")
        fraction = json.number("fraction") ?? 0
    }

    var busy: Bool { tasks.contains { $0.phase.pausable } }
    var unfinished: Int { tasks.count { !$0.phase.finished } }
    var filesDone: Int { tasks.filter { $0.phase == .done }.reduce(0) { $0 + $1.filesDone } }

    /// 没传完的在前，按加入顺序；已结束的从新到旧。
    var ordered: [TransferTask] { tasks.filter { !$0.phase.finished } + tasks.filter(\.phase.finished).reversed() }

    /// 收起时显示的一句话。
    var summary: (tone: QueueTone, text: String) {
        func any(_ phases: TaskPhase...) -> Bool { tasks.contains { phases.contains($0.phase) } }
        if tasks.contains(where: \.phase.active) { return (.active, "正在传输 · \(Int(fraction * 100))%") }
        if any(.interrupted, .failed) { return (.broken, "有未完成文件") }
        if any(.paused) { return (.paused, "有未完成文件") }
        if any(.waiting) { return (.active, "等待传输") }
        return filesDone > 0 ? (.done, "已传输 \(filesDone) 个文件") : (.idle, "暂无任务")
    }
}

enum FileLink: Equatable {
    case connecting(String)
    case connected
    case lost(String, retrying: Bool)

    init(_ json: JSON?) {
        let text = json?.text("text") ?? ""
        switch json?.text("state") {
        case "connected": self = .connected
        case "lost": self = .lost(text, retrying: json?.bool("retrying") == true)
        default: self = .connecting(text)
        }
    }

    var lost: Bool { if case .lost = self { true } else { false } }
}
