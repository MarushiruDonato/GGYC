import BackgroundTasks
import UIKit

/// 有文件在传时，请系统让应用切到后台后接着运行。进度由系统显示在灵动岛和锁屏上，
/// 用户可以在那里停止。系统不允许时退回普通的后台时间，只有几十秒。
final class FilesKeeper {
    private static let prefix = "\(Bundle.main.bundleIdentifier ?? "io.ggyc.ios").files."
    private let files: FilesController
    private var task: BGContinuedProcessingTask?
    /// 这一批已经申请过。没批准也不反复申请。
    private var asked: String?
    private var spare = UIBackgroundTaskIdentifier.invalid

    init(_ files: FilesController) { self.files = files }

    /// 队列或状态有变化时调用。
    func update() {
        guard files.busy else { return finish(true) }
        // 只能在前台申请
        if asked == nil, files.visible { ask() }
        guard let task else { return }
        task.progress.totalUnitCount = 1_000_000
        task.progress.completedUnitCount = Int64(files.queue.fraction * 1_000_000)
        if task.subtitle != subtitle { task.updateTitle(title, subtitle: subtitle) }
    }

    /// 切到后台时还没有拿到长时间运行的许可，就先多要一点时间。
    func leaving() {
        guard files.busy, task == nil, spare == .invalid else { return }
        spare = UIApplication.shared.beginBackgroundTask { [weak self] in self?.endSpare() }
    }

    func returned() { endSpare() }

    private var title: String { "文件传输" + (files.device.map { " · \($0.name)" } ?? "") }

    private var subtitle: String {
        if files.queue.conflict != nil { return "有同名文件等待确认" }
        if let work = files.work, !files.queue.busy { return work.label }
        return files.queue.summary.text
    }

    private func ask() {
        let id = Self.prefix + UUID().uuidString
        asked = id
        BGTaskScheduler.shared.register(forTaskWithIdentifier: id, using: .main) { [weak self] task in
            guard let self, let task = task as? BGContinuedProcessingTask, asked == id else { return task.setTaskCompleted(success: true) }
            begin(task)
        }
        let request = BGContinuedProcessingTaskRequest(identifier: id, title: title, subtitle: subtitle)
        request.strategy = .fail
        try? BGTaskScheduler.shared.submit(request)
    }

    private func begin(_ task: BGContinuedProcessingTask) {
        self.task = task
        endSpare()
        // 系统收回了时间，或者用户在锁屏上点了停止。回调不一定在主线程
        task.expirationHandler = { @Sendable [weak self] in
            Task { @MainActor in self?.expired() }
        }
        update()
    }

    private func expired() {
        guard task != nil else { return }
        files.interrupted()
        finish(false)
    }

    private func finish(_ success: Bool) {
        task?.setTaskCompleted(success: success)
        task = nil
        // 被停下的这一批不再申请，等它暂停完
        if success { asked = nil }
        endSpare()
    }

    private func endSpare() {
        guard spare != .invalid else { return }
        UIApplication.shared.endBackgroundTask(spare)
        spare = .invalid
    }
}
