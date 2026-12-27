import Observation
import PhotosUI
import SwiftUI

/// 一侧正在浏览的目录。
@Observable
final class Pane {
    let side: Side
    /// 还没有打开过任何目录时为空。
    var path: String?
    var folder = Folder() { didSet { arrange() } }
    var loading = false
    var error = ""
    var filter: String? { didSet { arrange() } }
    var naming = false
    var sort = FileSort() { didSet { arrange() } }
    var selected: Set<String> = []
    /// 从传输队列定位过来，或刚新建、改名的那一项。
    var highlight: String?
    var history: [String] = []
    /// 每换一个目录加一，列表回到顶部。
    var visit = 0
    private(set) var shown: [FileItem] = []
    @ObservationIgnored var job: Task<Void, Never>?

    init(_ side: Side) { self.side = side }

    private func arrange() { shown = folder.items.arranged(filter: filter ?? "", sort: sort) }

    var chosen: [FileItem] { selected.isEmpty ? [] : folder.items.filter { selected.contains($0.name) } }
    /// 盘符不能勾选。
    var selectable: [FileItem] { shown.filter { $0.path == nil } }

    var count: String {
        (filter ?? "").trimmingCharacters(in: .whitespaces).isEmpty ? "共 \(folder.items.count) 项" : "筛选到 \(shown.count) / \(folder.items.count) 项"
    }

    func toggle(_ item: FileItem) {
        if selected.remove(item.name) == nil { selected.insert(item.name) }
    }

    /// 菜单作用在哪些项上：长按的那一项在勾选里时是全部勾选的，否则只是它自己。
    func targets(_ item: FileItem) -> [FileItem] {
        item.path != nil ? [] : selected.contains(item.name) ? chosen : [item]
    }

    func reset() {
        job?.cancel()
        path = nil
        folder = Folder()
        loading = false
        error = ""
        filter = nil
        naming = false
        selected = []
        highlight = nil
        history = []
    }
}

/// 等用户确认的改名或删除。
enum Ask: Equatable {
    case rename(Side, dir: String, FileItem)
    case delete(Side, dir: String, [FileItem])
}

/// 正在进行的复制、改名或删除，一次只做一件。`stopped` 为空的不能中途停下。
struct Work: Equatable {
    let id = UUID()
    let side: Side
    let label: String
    var stopped: String?
}

/// 应用持有一个文件传输会话，页面收起后仍可以继续。规则与安卓端一致。
@Observable
final class FilesController {
    private(set) var device: Device?
    private(set) var link = FileLink.connecting("正在联系对方…")
    private(set) var queue = TransferQueue()
    private(set) var message = ""
    private(set) var clip: Clip?
    var ask: Ask?
    private(set) var work: Work?
    /// 手机上正在看哪一侧。
    var side = Side.remote
    /// 传输队列展开着。
    var expanded = false
    var presented = false
    private(set) var visible = true
    let remote = Pane(.remote)
    let local = Pane(.local)
    private(set) var remotePlaces: [Place] = []
    private var favorites: [Side: [String]] = [:]
    private var widths: [Side: [Double]] = [:]

    @ObservationIgnored let remotePaths = RemotePaths()
    @ObservationIgnored let localPaths = LocalPaths(roots: Storage.places)
    @ObservationIgnored private let app: Journal
    @ObservationIgnored private let prefs: Preferences
    @ObservationIgnored private var keeper: FilesKeeper?
    /// 打开和关闭依次进行：重新打开时要等上一次的进度存完。
    @ObservationIgnored private var turn: Task<Void, Never>?
    @ObservationIgnored private var running: Task<Void, Never>?
    @ObservationIgnored private var working: Task<Void, Never>?
    @ObservationIgnored private var messageTimer: Task<Void, Never>?
    @ObservationIgnored private var swept = false

    init(app: Journal, prefs: Preferences) {
        self.app = app
        self.prefs = prefs
        keeper = FilesKeeper(self)
    }

    /// 还有事情没做完，切到后台要接着运行，离开页面要提醒。
    var busy: Bool { queue.busy || work != nil }

    func pane(_ side: Side) -> Pane { side == .remote ? remote : local }
    func paths(_ side: Side) -> any PathStyle { side == .remote ? remotePaths : localPaths }
    func places(_ side: Side) -> [Place] { side == .remote ? remotePlaces : Storage.places }
    func favorites(_ side: Side) -> [String] { favorites[side] ?? [] }

    /// iPad 上日期和大小两列的宽度。
    func columns(_ side: Side) -> (date: Double, size: Double) {
        let known = widths[side] ?? prefs.columns(side) ?? []
        return known.count == 2 ? (known[0], known[1]) : (104, 80)
    }
    func resize(_ side: Side, date: Double, size: Double) {
        widths[side] = [min(200, max(64, date)), min(160, max(56, size))]
    }
    func saveColumns(_ side: Side) {
        let (date, size) = columns(side)
        prefs.saveColumns(side, [date, size])
    }

    // MARK: 打开和关闭

    func open(_ target: Device) {
        presented = true
        let again = device?.id == target.id
        if again, running != nil { return }
        let previous = again ? nil : device
        if let previous, queue.busy { say("和「\(previous.name)」的传输已暂停，重新打开后可以继续") }
        running?.cancel()
        device = target
        link = .connecting("正在联系对方…")
        queue = TransferQueue()
        swept = false
        // 上次没打开或点重连时是同一台电脑，浏览到哪里和复制了什么都留着
        if !again {
            dropWork()
            expanded = false
            side = .remote
            remote.reset()
            local.reset()
            remotePlaces = []
            favorites = [.remote: prefs.favorites(target.id), .local: prefs.favorites(nil)]
        }
        if local.path == nil { go(.local, Storage.root, remember: false) }
        app.record("打开文件传输")
        running = Task {
            await attempt({
                link = .lost($0, retrying: false)
                running = nil
            }) {
                try await inTurn { [self] in
                    if let previous { _ = try await command(previous.id, "close") }
                    _ = try await command(target.id, "open", ["name": prefs.settings().name])
                }.value
                try await follow(target.id)
            }
        }
    }

    private func inTurn(_ work: @escaping () async throws -> Void) -> Task<Void, any Error> {
        let before = turn
        let task = Task {
            await before?.value
            try await work()
        }
        turn = Task { _ = await task.result }
        return task
    }

    /// 没传完的暂停并存好，下次打开后点「继续」。
    func close() {
        presented = false
        guard let id = device?.id else { return }
        reset()
        _ = inTurn { [self] in
            await attempt({ _ in app.record("关闭文件传输失败") }) { _ = try await command(id, "close") }
        }
    }

    /// 已取消配对。原生层会清掉任务和进度，这里不能再让它保存。
    func forget(_ id: String) {
        if device?.id == id {
            presented = false
            reset()
        }
        Storage.sweep(id, keeping: [])
    }

    private func reset() {
        running?.cancel()
        running = nil
        dropWork()
        device = nil
        queue = TransferQueue()
        remote.reset()
        local.reset()
        keeper?.update()
    }

    private func dropWork() {
        working?.cancel()
        work = nil
        clip = nil
        ask = nil
    }

    private func command(_ id: String, _ action: String, _ params: [String: Any] = [:]) async throws -> JSON {
        var command = params
        command["do"] = action
        return try await Bridge.request(["op": "files", "device": id, "command": command])
    }

    private func send(_ action: String, _ params: [String: Any] = [:]) {
        guard let id = device?.id else { return }
        Task { await attempt(say) { _ = try await command(id, action, params) } }
    }

    private func follow(_ id: String) async throws {
        var version = 0
        while true {
            let state = try await command(id, "state", ["version": version])
            try Task.checkCancellation()
            if state.has("version") {
                version = state.int("version")
                apply(state)
            }
            try await Task.sleep(for: visible ? .milliseconds(250) : .seconds(1))
        }
    }

    private func apply(_ state: JSON) {
        let before = Dictionary(uniqueKeysWithValues: queue.tasks.map { ($0.id, $0.phase) }), was = link
        link = FileLink(state.object("link"))
        queue = TransferQueue(state)
        if let known = state.object("places") {
            remotePlaces = known.objects("places").map { Place(label: $0.text("label"), path: $0.text("path")) }
            if link == .connected, was != link {
                if remote.path == nil { go(.remote, remotePaths.normalize(known.text("home")), remember: false) } else { refresh(.remote) }
            }
        }
        if let notice = state.strings("notices").last { say(notice) }
        let unfinished = Set(queue.tasks.filter { !$0.phase.finished }.compactMap(\.local))
        for task in queue.tasks where task.phase.finished && before[task.id]?.finished != true {
            if task.upload, let local = task.local, !unfinished.contains(local) { Storage.release(local) }
            guard task.phase == .done, !task.past else { continue }
            let side: Side = task.upload ? .remote : .local
            if let path = pane(side).path, paths(side).same(path, task.dest) { refresh(side) }
        }
        if !swept, work == nil, let device {
            swept = true
            Storage.sweep(device.id, keeping: unfinished)
        }
        keeper?.update()
    }

    func setForeground(_ on: Bool) {
        visible = on
        guard device != nil else { return }
        guard on else {
            keeper?.leaving()
            return
        }
        keeper?.returned()
        // 在「文件」里可能改过；后台被冻结期间连接可能已经断了
        refresh(.local)
        if link.lost { reconnect() }
    }

    /// 系统不让在后台继续了。
    func interrupted() {
        pause()
        stopWork()
        say("后台传输被停止，已暂停。点「继续」可以接着传")
    }

    /// 底部的提示，过几秒自己消失。
    func say(_ text: String) {
        message = text
        UIAccessibility.post(notification: .announcement, argument: text)
        messageTimer?.cancel()
        messageTimer = Task {
            try? await Task.sleep(for: .seconds(3.2))
            if !Task.isCancelled { message = "" }
        }
    }

    // MARK: 浏览

    private func browse(_ side: Side, _ action: String, _ params: [String: Any]) async throws -> JSON {
        var what = params
        what["do"] = action
        var target: Any = NSNull()
        if side == .remote {
            guard let id = device?.id else { throw BridgeError(message: "文件传输已关闭") }
            target = id
        }
        return try await Bridge.run(["kind": "files", "device": target, "browse": what])
    }

    /// 打开目录。打不开时留在原来的位置，只提示原因。
    func go(_ side: Side, _ path: String, remember: Bool = true, highlight: String? = nil, arrived: @escaping () -> Void = {}) {
        let pane = pane(side), from = pane.path
        pane.job?.cancel()
        pane.loading = true
        pane.job = Task {
            await attempt({ reason in
                pane.loading = false
                if pane.path == nil { pane.error = reason } else { say(reason) }
            }) {
                let folder = side == .remote && path.isEmpty ? computer : Folder(try await browse(side, "list", ["path": path]))
                try Task.checkCancellation()
                let moved = from != path
                if moved, remember, let from { pane.history.append(from) }
                pane.path = path
                pane.folder = folder
                pane.error = ""
                pane.loading = false
                if moved {
                    pane.selected = []
                    pane.filter = nil
                    pane.naming = false
                    pane.visit += 1
                } else {
                    pane.selected.formIntersection(folder.items.map(\.name))
                }
                pane.highlight = highlight
                arrived()
            }
        }
    }

    private var computer: Folder {
        Folder(items: remotePlaces.filter { remotePaths.isDrive($0.path) }.map { FileItem(name: $0.label, dir: true, path: $0.path) },
               files: false, folders: false)
    }

    func enter(_ side: Side, _ item: FileItem) {
        guard let here = pane(side).path else { return }
        go(side, item.path ?? paths(side).join(here, item.name))
    }

    func back(_ side: Side) {
        let pane = pane(side)
        guard let path = pane.history.last else { return }
        go(side, path, remember: false) { _ = pane.history.popLast() }
    }

    func parent(_ side: Side) -> String? { pane(side).path.flatMap { paths(side).parent($0) } }
    func up(_ side: Side) { if let parent = parent(side) { go(side, parent) } }

    func refresh(_ side: Side) {
        if let path = pane(side).path {
            go(side, path, remember: false, highlight: pane(side).highlight)
        } else if side == .local {
            go(.local, Storage.root, remember: false)
        } else {
            reconnect()
        }
    }

    func mkdir(_ side: Side, _ typed: String) {
        let pane = pane(side), name = typed.trimmingCharacters(in: .whitespaces)
        guard let parent = pane.path else { return }
        if let problem = nameProblem(name) { return say(problem) }
        Task {
            await attempt(say) {
                _ = try await browse(side, "mkdir", ["parent": parent, "name": name])
                pane.naming = false
                if pane.path == parent { go(side, parent, remember: false, highlight: name) }
            }
        }
    }

    func isFavorite(_ side: Side, _ path: String) -> Bool { favorites(side).contains { paths(side).same($0, path) } }

    func toggleFavorite(_ side: Side, _ path: String) {
        editFavorites(side) { list in
            let kept = list.filter { !paths(side).same($0, path) }
            return kept.count == list.count ? kept + [path] : kept
        }
    }

    // MARK: 传输

    /// 不能放进 `to` 这一侧时说明原因，可以时返回目标目录。
    private func destination(_ to: Side, folders: Bool, files: Bool) -> String? {
        let pane = pane(to)
        guard let path = pane.path, !path.isEmpty else {
            say(to == .remote ? "请先在「远端」打开要保存到的文件夹" : "请先在「本机」打开要保存到的文件夹")
            return nil
        }
        if (folders && !pane.folder.folders) || (files && !pane.folder.files) {
            say("目标文件夹是只读的，不能保存到这里")
            return nil
        }
        return path
    }

    func transfer(_ from: Side, _ items: [FileItem]) {
        guard let dir = pane(from).path, !items.isEmpty,
              let dest = destination(from.other, folders: items.contains(where: \.dir), files: items.contains { !$0.dir }) else { return }
        pane(from).selected = []
        enqueue(from, dir, items, dest)
    }

    private func enqueue(_ from: Side, _ dir: String, _ items: [FileItem], _ dest: String) {
        add(upload: from == .local, items.map {
            ["path": $0.path ?? paths(from).join(dir, $0.name), "name": $0.name, "dir": $0.dir, "size": $0.size]
        }, dest)
    }

    private func add(upload: Bool, _ items: [[String: Any]], _ dest: String) {
        send("add", ["upload": upload, "items": items, "dest": dest])
        expanded = true
    }

    /// 发送系统选择器给的文件。`load` 取出第几个，可能要等 iCloud 下载。
    private func sendPicked(_ count: Int, load: @escaping (Int) async throws -> URL) {
        guard count > 0, let id = device?.id, let dest = destination(.remote, folders: false, files: true) else { return }
        manage(.local, "正在读取所选的 \(count) 项…", stopped: "已停止，没有发送") { [self] in
            var items: [[String: Any]] = [], failed = 0
            do {
                for index in 0..<count {
                    do {
                        items.append(try Storage.stage(try await load(index), for: id))
                    } catch {
                        failed += 1
                    }
                    try Task.checkCancellation()
                }
            } catch {
                items.forEach { Storage.release($0["path"] as? String ?? "") }
                throw error
            }
            if !items.isEmpty { add(upload: true, items, dest) }
            if failed > 0 { say("\(failed) 项读取失败，没有发送") }
        }
    }

    func sendPicked(_ files: [URL]) { sendPicked(files.count) { files[$0] } }

    func sendPicked(_ photos: [PhotosPickerItem]) {
        sendPicked(photos.count) {
            guard let media = try await photos[$0].loadTransferable(type: PickedMedia.self) else { throw CocoaError(.fileReadUnknown) }
            return media.file
        }
    }

    func pause(_ id: Int64? = nil) { send("pause", ["id": id ?? NSNull()]) }
    func resume(_ id: Int64? = nil) { send("resume", ["id": id ?? NSNull()]) }
    func cancel(_ id: Int64? = nil) { send("cancel", ["id": id ?? NSNull()]) }
    func remove(_ id: Int64? = nil) { send("remove", ["id": id ?? NSNull()]) }

    func reconnect() {
        guard let device else { return }
        // 没能打开的重新打开，断了的马上再连
        if running != nil { send("reconnect") } else { open(device) }
    }

    func resolve(_ conflict: Conflict, _ decision: String, always: Bool) {
        queue.conflict = nil
        send("resolve", ["conflict": conflict.id, "decision": decision, "always": always])
    }

    /// 选择器给的文件不在本机栏里，不能定位。
    func locatable(_ task: TransferTask) -> Bool { task.local?.hasPrefix(Storage.root + "/") == true }

    /// 在本机栏里找到这个任务的文件。
    func locate(_ task: TransferTask) {
        guard locatable(task), let path = task.local, let slash = path.lastIndex(of: "/") else { return }
        let name = String(path[path.index(after: slash)...])
        go(.local, String(path[..<slash]), highlight: name) { [self] in
            if !local.folder.items.contains(where: { $0.name == name }) { say("找不到这个文件，可能已被移动或删除") }
        }
        side = .local
        expanded = false
    }

    // MARK: 管理文件
    // 两侧都能用。同一侧粘贴是在那台设备上直接复制，跨侧粘贴走传输队列。

    func copy(_ side: Side, _ items: [FileItem]) {
        guard let dir = pane(side).path, let first = items.first else { return }
        clip = Clip(side: side, dir: dir, items: items)
        pane(side).selected = []
        say("已复制" + (items.count == 1 ? "：\(first.name)" : " \(items.count) 项") + "，可以粘贴到任意一侧")
    }

    /// 能不能粘贴到 `into` 里，为空时是当前文件夹。
    func canPaste(_ side: Side, into: FileItem? = nil) -> Bool {
        guard let items = clip?.items else { return false }
        if let into { return !into.locked }
        let pane = pane(side)
        return pane.path?.isEmpty == false && items.allSatisfy { $0.dir ? pane.folder.folders : pane.folder.files }
    }

    func paste(_ side: Side, into: FileItem? = nil) {
        guard let clip, let first = clip.items.first else { return }
        let pane = pane(side)
        guard canPaste(side, into: into), let here = pane.path else { return say("需要管理员权限，不能粘贴到这里") }
        let dest = into.map { $0.path ?? paths(side).join(here, $0.name) } ?? here
        if clip.side != side { return enqueue(clip.side, clip.dir, clip.items, dest) }
        let before = Set(pane.folder.items.map(\.name))
        manage(side, "正在复制 \(clip.items.count) 项…", stopped: "已停止复制，复制好的留着") { [self] in
            let result = Outcome(try await browse(side, "copy", ["dir": clip.dir, "names": clip.items.map(\.name), "to": dest]))
            say(result.report("粘贴", first.name))
            // 刷新后滚到新出现的那一项
            if pane.path == dest {
                go(side, dest, remember: false) { pane.highlight = pane.shown.first { !before.contains($0.name) }?.name }
            }
        }
    }

    func stopWork() {
        guard let work, let text = work.stopped else { return }
        working?.cancel()
        self.work = nil
        say(text)
        keeper?.update()
        Task {
            // 没复制完的那一项要等一会儿才清掉
            try? await Task.sleep(for: .milliseconds(600))
            if device != nil { refresh(work.side) }
        }
    }

    func askRename(_ side: Side, _ item: FileItem) { editing(side, [item]) { .rename(side, dir: $0, item) } }
    func askDelete(_ side: Side, _ items: [FileItem]) { editing(side, items) { .delete(side, dir: $0, items) } }

    private func editing(_ side: Side, _ items: [FileItem], _ make: (String) -> Ask) {
        guard let dir = pane(side).path else { return }
        guard pane(side).folder.editable(items) else { return say("需要管理员权限，只能复制，不能修改") }
        message = ""
        ask = make(dir)
    }

    /// 名字不能用时说明原因，留在输入框里。
    func rename(_ side: Side, _ dir: String, _ item: FileItem, to typed: String) {
        let pane = pane(side), style = paths(side), name = typed.trimmingCharacters(in: .whitespaces)
        if name == item.name { return ask = nil }
        if let problem = nameProblem(name) { return say(problem) }
        let taken = pane.path == dir && pane.folder.items.contains { $0.name != item.name && $0.name.lowercased() == name.lowercased() }
        if taken { return say("已存在同名项目：\(name)") }
        let from = style.join(dir, item.name), to = style.join(dir, name)
        let started = manage(side, "正在重命名…") { [self] in
            _ = try await browse(side, "rename", ["dir": dir, "name": item.name, "to": name])
            relocate(side) { style.relocate($0, from: from, to: to) ?? $0 }
            if clip?.side == side, let here = clip?.dir, style.same(here, dir), let at = clip?.items.firstIndex(where: { $0.name == item.name }) {
                clip?.items[at].name = name
            }
            say("已重命名为：\(name)")
            if pane.path == dir {
                if pane.selected.remove(item.name) != nil { pane.selected.insert(name) }
                go(side, dir, remember: false, highlight: name)
            }
        }
        if started { ask = nil }
    }

    func delete(_ side: Side, _ dir: String, _ items: [FileItem]) {
        guard let first = items.first else { return }
        let pane = pane(side)
        let started = manage(side, "正在删除 \(items.count) 项…") { [self] in
            let result = Outcome(try await browse(side, "remove", ["dir": dir, "names": items.map(\.name)]))
            if result.failed == 0 { forgetPaths(side, dir, items) }
            say(result.report("删除", first.name))
            if pane.path == dir { refresh(side) }
        }
        guard started else { return }
        ask = nil
        pane.selected.subtract(items.map(\.name))
    }

    /// 收藏、返回记录和剪贴板里的路径跟着改名。
    private func relocate(_ side: Side, _ move: (String) -> String) {
        editFavorites(side) { $0.map(move) }
        let pane = pane(side)
        pane.history = pane.history.map(move)
        if let clip, clip.side == side { self.clip?.dir = move(clip.dir) }
        // 改名期间已经进到里面去了
        pane.path = pane.path.map(move)
    }

    private func forgetPaths(_ side: Side, _ dir: String, _ items: [FileItem]) {
        let style = paths(side), gone = items.map { style.join(dir, $0.name) }
        func lost(_ path: String) -> Bool { gone.contains { style.relocate(path, from: $0, to: "") != nil } }
        editFavorites(side) { $0.filter { !lost($0) } }
        pane(side).history.removeAll(where: lost)
        guard let clip, clip.side == side else { return }
        if lost(clip.dir) { return self.clip = nil }
        guard style.same(clip.dir, dir) else { return }
        let names = Set(items.map(\.name)), kept = clip.items.filter { !names.contains($0.name) }
        self.clip = kept.isEmpty ? nil : Clip(side: side, dir: clip.dir, items: kept)
    }

    private func editFavorites(_ side: Side, _ edit: ([String]) -> [String]) {
        let now = edit(favorites(side))
        guard now != favorites(side) else { return }
        favorites[side] = now
        prefs.saveFavorites(side == .remote ? device?.id : nil, now)
    }

    /// 开始一件管理操作。上一件还没做完时只提示，返回 false。
    @discardableResult
    private func manage(_ side: Side, _ label: String, stopped: String? = nil, _ act: @escaping () async throws -> Void) -> Bool {
        if work != nil {
            say("请等当前操作完成")
            return false
        }
        let mine = Work(side: side, label: label, stopped: stopped)
        work = mine
        working = Task {
            // 很快就能做完的不必申请后台运行
            let slow = Task {
                try await Task.sleep(for: .seconds(1))
                keeper?.update()
            }
            await attempt(say, act)
            slow.cancel()
            if work == mine {
                work = nil
                keeper?.update()
            }
        }
        return true
    }
}
