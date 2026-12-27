import Foundation
import Testing

struct FilesTests {
    private let remote = RemotePaths()
    private let local = LocalPaths(roots: [Place(label: "GG远程", path: "/app/Documents"), Place(label: "其他", path: "/other")])

    @Test func remotePathsAreCleanedUp() {
        for (raw, wanted) in [
            "d:": "D:\\", "D:/a/b/": "D:\\a\\b", " \"C:\\Program Files\" ": "C:\\Program Files",
            "\\\\nas\\share\\\\x": "\\\\nas\\share\\x", "此电脑": "", "": "", "/Users//me/": "/Users/me", "/": "/", "/a:b": "/a:b",
        ] { #expect(remote.normalize(raw) == wanted, "\(raw)") }
    }

    @Test func remoteParentsStopAtTheTop() {
        #expect(remote.parent("D:\\a") == "D:\\")
        #expect(remote.parent("D:\\") == "")
        #expect(remote.parent("") == nil)
        // 只有服务器名的地址浏览不了，共享文件夹的上级直接是此电脑
        #expect(remote.parent("\\\\nas\\share\\x") == "\\\\nas\\share")
        #expect(remote.parent("\\\\nas\\share") == "")
        #expect(remote.parent("/Users/me") == "/Users")
        #expect(remote.parent("/Users") == "/")
        #expect(remote.parent("/") == nil)
    }

    @Test func crumbsLeadBackToEachFolder() {
        #expect(remote.crumbs("D:\\a\\b") == [Crumb(label: "D:", path: "D:\\"), Crumb(label: "a", path: "D:\\a"), Crumb(label: "b", path: "D:\\a\\b")])
        #expect(remote.crumbs("/a/b") == [Crumb(label: "/", path: "/"), Crumb(label: "a", path: "/a"), Crumb(label: "b", path: "/a/b")])
        #expect(remote.join("D:\\", "a") == "D:\\a")
        #expect(remote.join("/", "a") == "/a")
        #expect(remote.same("D:\\Work", "d:\\work"))
        #expect(!remote.same("/Work", "/work"))
    }

    @Test func localPathsStayInsideTheAppFolder() {
        #expect(local.normalize("/app/Documents/照片/") == "/app/Documents/照片")
        #expect(local.normalize("照片") == "/app/Documents/照片")
        #expect(local.normalize("其他") == "/other")
        #expect(local.crumbs("/app/Documents/a").map(\.label) == ["GG远程", "a"])
        #expect(local.parent("/app/Documents/a") == "/app/Documents")
        #expect(local.parent("/app/Documents") == nil)
        #expect(local.leaf("/app/Documents") == "GG远程")
    }

    @Test func pathsFollowARenamedFolder() {
        #expect(remote.relocate("d:\\OLD", from: "D:\\old", to: "D:\\new") == "D:\\new")
        #expect(remote.relocate("D:\\old\\a", from: "D:\\old", to: "D:\\new") == "D:\\new\\a")
        // 只是开头相同的名字不受影响
        #expect(remote.relocate("D:\\old2", from: "D:\\old", to: "D:\\new") == nil)
        #expect(remote.relocate("/a1/b", from: "/a", to: "/c") == nil)
        #expect(remote.relocate("/s/a/b", from: "/s/a", to: "/s/c") == "/s/c/b")
        #expect(local.relocate("/s/a/b", from: "/s/a", to: "/s/c") == "/s/c/b")
    }

    @Test func onlyWritableItemsCanBeEdited() {
        let file = FileItem(name: "a.txt")
        let folder = Folder(items: [file])
        #expect(folder.editable([file, FileItem(name: "b", dir: true)]))
        #expect(!folder.editable([]))
        #expect(!folder.editable([file, FileItem(name: "b", dir: true, locked: true)]))
        #expect(!folder.editable([FileItem(name: "C:", dir: true, path: "C:\\")]))
        #expect(!Folder(items: [file], files: false, folders: false).editable([file]))
    }

    @Test func renamingSelectsTheNameWithoutItsExtension() {
        for (name, stem) in ["a.tar.gz": "a.tar", "README": "README", ".nomedia": ".nomedia"] { #expect(FileItem(name: name).stem == stem) }
        #expect(FileItem(name: "v1.2", dir: true).stem == "v1.2")
    }

    @Test func batchResultsAreExplained() {
        #expect(Outcome(done: 1, failed: 0).report("删除", "a.txt") == "已删除：a.txt")
        #expect(Outcome(done: 3, failed: 0).report("粘贴", "a.txt") == "已粘贴 3 项")
        #expect(Outcome(done: 0, failed: 1, reason: "没有权限").report("删除", "a.txt") == "没有权限")
        #expect(Outcome(done: 2, failed: 1, reason: "没有权限").report("删除", "a.txt") == "1 项没能删除（没有权限），其余 2 项已完成")
    }

    @Test func foldersComeFirstWhateverTheOrder() {
        let items = [FileItem(name: "b.txt", size: 5, mtime: 30), FileItem(name: "Z", dir: true, mtime: 10),
                     FileItem(name: "A.txt", size: 9, mtime: 20), FileItem(name: "m", dir: true, mtime: 40)]
        func names(_ sort: FileSort, _ filter: String = "") -> [String] { items.arranged(filter: filter, sort: sort).map(\.name) }
        #expect(names(FileSort()) == ["m", "Z", "A.txt", "b.txt"])
        #expect(names(FileSort(ascending: false)) == ["Z", "m", "b.txt", "A.txt"])
        #expect(names(FileSort(key: .modified, ascending: false)) == ["m", "Z", "b.txt", "A.txt"])
        #expect(names(FileSort(), " TXT ") == ["A.txt", "b.txt"])
        #expect(FileSort().pick(.name) == FileSort(ascending: false))
        #expect(FileSort().pick(.size) == FileSort(key: .size, ascending: false))
    }

    @Test func namesFromPickersWorkOnTheComputer() {
        #expect(portableName("会议 10:30?.jpg") == "会议 10_30_.jpg")
        #expect(portableName(" . ") == "文件")
        #expect(portableName(nil) == "文件")
        #expect(nameProblem("a/b") != nil)
        #expect(nameProblem("  ") != nil)
        #expect(nameProblem("新建 文件夹") == nil)
    }

    @Test func sizesAndTimesReadNaturally() {
        #expect([512, 76_493, 1_520_435, 300_312_166, 2 << 30].map { Int64($0).sizeText } == ["512 B", "74.7 KB", "1.45 MB", "286.4 MB", "2.00 GB"])
        #expect([45, 125, 3_670].map { Int64($0).remainingText } == ["剩余 45 秒", "剩余 2 分 5 秒", "剩余 1 小时 1 分"])
        #expect(Int64(0).fileTime() == "—")
        let now = Date.now, ms = Int64(now.timeIntervalSince1970 * 1000)
        #expect(ms.fileTime(now: now).count == 11)
        #expect((ms - 400 * 86_400_000).fileTime(now: now).count == 10)
    }

    private func task(_ id: Int, _ state: String, _ extra: String = "") -> String {
        #"{"id":\#(id),"upload":true,"name":"a.zip","state":"\#(state)","files_done":2,"files_total":3\#(extra)}"#
    }
    private func queue(_ tasks: String...) -> TransferQueue {
        TransferQueue(JSON(text: #"{"tasks":[\#(tasks.joined(separator: ","))],"fraction":0.446}"#))
    }

    @Test func drawerShowsTheMostUrgentState() {
        func check(_ states: [String], _ tone: QueueTone, _ text: String) {
            let tasks = states.enumerated().map { task($0, $1) }.joined(separator: ",")
            let summary = queue(tasks).summary
            #expect(summary.tone == tone && summary.text == text, "\(states)")
        }
        check(["paused", "running", "interrupted"], .active, "正在传输 · 44%")
        check(["paused", "failed", "waiting"], .broken, "有未完成文件")
        check(["paused", "done"], .paused, "有未完成文件")
        check(["waiting", "done"], .active, "等待传输")
        check(["done", "done", "cancelled"], .done, "已传输 4 个文件")
        check(["cancelled"], .idle, "暂无任务")
    }

    @Test func taskStatusExplainsWhatHappened() {
        let tasks = queue(
            task(1, "running", #","speed":1048576,"remaining":5"#), task(2, "running", #","speed":0,"remaining":null"#),
            task(3, "failed", #","reason":"磁盘空间不足""#), task(4, "paused", #","restarted":true,"reason":null"#), task(5, "done")
        ).tasks
        #expect(tasks.map(\.status) == ["1.00 MB/s · 剩余 5 秒", "0 B/s", "磁盘空间不足", "已暂停 · 已重新开始", "已发送"])
        #expect(queue(task(1, "done"), task(2, "waiting"), task(3, "cancelled"), task(4, "running")).ordered.map(\.id) == [2, 4, 3, 1])
    }

    @Test func linkStateIsRead() {
        #expect(FileLink(JSON(text: #"{"state":"connected"}"#)) == .connected)
        #expect(FileLink(JSON(text: #"{"state":"lost","text":"对方已离线","retrying":true}"#)) == .lost("对方已离线", retrying: true))
        #expect(FileLink(JSON(text: #"{"state":"connecting","text":"正在联系对方…"}"#)) == .connecting("正在联系对方…"))
    }

    @Test func pickedFilesAreKeptUntilSent() throws {
        let device = "test-\(UUID().uuidString)"
        defer { try? FileManager.default.removeItem(at: Storage.outgoing(device)) }
        func pick(_ name: String) throws -> String {
            let file = URL.temporaryDirectory.appending(path: name)
            try Data(count: 5).write(to: file)
            let item = try Storage.stage(file, for: device)
            #expect(item["size"] as? Int == 5)
            return try #require(item["path"] as? String)
        }
        let a = try pick("a 1.txt"), b = try pick("b.txt"), c = try pick("c.txt")
        func exists(_ path: String) -> Bool { FileManager.default.fileExists(atPath: path) }
        #expect(exists(a) && a.hasSuffix("/a 1.txt"))
        Storage.release(a)
        #expect(!exists(a) && exists(b))
        Storage.sweep(device, keeping: [c])
        #expect(!exists(b) && exists(c))
        // 不是存放处的文件不能删
        let own = URL.temporaryDirectory.appending(path: "own.txt")
        try Data().write(to: own)
        Storage.release(own.path(percentEncoded: false))
        #expect(exists(own.path(percentEncoded: false)))
    }

    @Test func unfinishedTasksFollowTheMovedAppFolder() throws {
        let folder = URL.temporaryDirectory.appending(path: UUID().uuidString, directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let file = folder.appending(path: "x.json")
        try #"{"a":"/old/1/Documents/照片","b":"/old/12/Documents"}"#.write(to: file, atomically: true, encoding: .utf8)
        Storage.relocate(from: "/old/1", to: "/new/2", tasks: folder)
        #expect(try String(contentsOf: file, encoding: .utf8) == #"{"a":"/new/2/Documents/照片","b":"/old/12/Documents"}"#)
    }

    @Test func favoritesAreKeptPerDevice() {
        let suite = "files-\(UUID().uuidString)", data = UserDefaults(suiteName: suite)!
        defer { data.removePersistentDomain(forName: suite) }
        let prefs = Preferences(data)
        prefs.saveFavorites("x", ["D:\\a"])
        prefs.saveFavorites(nil, [Storage.root + "/照片"])
        #expect(prefs.favorites("x") == ["D:\\a"] && prefs.favorites("y").isEmpty)
        #expect(prefs.favorites(nil) == [Storage.root + "/照片"])
        // 更新应用后位置会变，存的是相对位置
        #expect(data.stringArray(forKey: "favorites") == ["/照片"])
        prefs.clear("x")
        #expect(prefs.favorites("x").isEmpty)
    }
}
