import CoreTransferable
import UIKit
import UniformTypeIdentifiers

/// 本机能浏览的只有应用自己的文件夹，它也显示在系统的「文件」里。
/// 相册和其他应用的文件由系统选择器交给我们，先放进 `outgoing`，传完就删。
nonisolated enum Storage {
    static let root = URL.documentsDirectory.path(percentEncoded: false).trimmingSuffix("/")
    static let places = [Place(label: "GG远程", path: root)]
    static let outgoing = URL.applicationSupportDirectory.appending(path: "Outgoing", directoryHint: .isDirectory)
    static let identity = URL.applicationSupportDirectory.appending(path: "Identity", directoryHint: .isDirectory)

    @MainActor static var device: String { UIDevice.current.userInterfaceIdiom == .pad ? "iPad" : "iPhone" }

    static func outgoing(_ device: String) -> URL { outgoing.appending(path: device, directoryHint: .isDirectory) }

    /// 把选择器给的文件移到存放处，换成一个上传来源。暂停后重新打开应用仍能继续传。
    static func stage(_ file: URL, for device: String) throws -> [String: Any] {
        let manager = FileManager.default
        var home = outgoing(device)
        let folder = home.appending(path: UUID().uuidString, directoryHint: .isDirectory)
        try manager.createDirectory(at: folder, withIntermediateDirectories: true)
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try home.setResourceValues(values)
        let name = portableName(file.lastPathComponent), kept = folder.appending(path: name)
        try manager.moveItem(at: file, to: kept)
        let size = try kept.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
        return ["path": kept.path(percentEncoded: false), "name": name, "size": size]
    }

    /// 传完或取消后删掉存放的那一份。不是我们存放的什么也不做。
    static func release(_ path: String) {
        guard path.hasPrefix(outgoing.path(percentEncoded: false)) else { return }
        try? FileManager.default.removeItem(at: URL(filePath: path).deletingLastPathComponent())
    }

    /// 清掉不再有任务用到的文件，比如上次没来得及删的。
    static func sweep(_ device: String, keeping: Set<String>) {
        let folders = (try? FileManager.default.contentsOfDirectory(at: outgoing(device), includingPropertiesForKeys: nil)) ?? []
        for folder in folders {
            let prefix = folder.path(percentEncoded: false).trimmingSuffix("/") + "/"
            if !keeping.contains(where: { $0.hasPrefix(prefix) }) { try? FileManager.default.removeItem(at: folder) }
        }
    }

    /// 更新应用后系统可能换掉应用文件夹的位置，没传完的任务里记的还是旧路径。
    static func relocate(from old: String, to new: String, tasks: URL) {
        guard old != new, !old.isEmpty else { return }
        let files = (try? FileManager.default.contentsOfDirectory(at: tasks, includingPropertiesForKeys: nil)) ?? []
        for file in files where file.pathExtension == "json" {
            guard let text = try? String(contentsOf: file, encoding: .utf8), text.contains(old + "/") else { continue }
            try? text.replacing(old + "/", with: new + "/").write(to: file, atomically: true, encoding: .utf8)
        }
    }
}

nonisolated extension String {
    func trimmingSuffix(_ suffix: String) -> String { hasSuffix(suffix) ? String(dropLast(suffix.count)) : self }
}

/// 从相册选的一项。系统给的文件在回调结束后就没了，所以先移到临时文件夹。
nonisolated struct PickedMedia: Transferable {
    let file: URL

    static var transferRepresentation: some TransferRepresentation {
        FileRepresentation(importedContentType: .movie, importing: take)
        FileRepresentation(importedContentType: .image, importing: take)
    }

    @Sendable private static func take(_ received: ReceivedTransferredFile) throws -> PickedMedia {
        let folder = URL.temporaryDirectory.appending(path: UUID().uuidString, directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let file = folder.appending(path: received.file.lastPathComponent)
        try FileManager.default.copyItem(at: received.file, to: file)
        return PickedMedia(file: file)
    }
}
