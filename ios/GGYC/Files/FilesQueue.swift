import SwiftUI

extension QueueTone {
    var color: Color {
        switch self {
        case .active: .accentColor
        case .broken: .danger
        case .paused: .warning
        case .done: .success
        case .idle: .secondary
        }
    }
}

/// 贴底的一条，点按或上滑展开队列。
struct QueueBar: View {
    let files: FilesController

    var body: some View {
        let (tone, text) = files.queue.summary
        Button { files.expanded = true } label: {
            HStack(spacing: 8) {
                Dot(color: tone.color)
                Text("传输队列").fontWeight(.semibold)
                Spacer(minLength: 8)
                Text(text).fontWeight(.medium).foregroundStyle(tone.color).monospacedDigit()
                Image(systemName: "chevron.up").font(.caption.weight(.bold)).foregroundStyle(.secondary)
            }
            .font(.subheadline).lineLimit(1).padding(.horizontal, 18).frame(height: 48).contentShape(.capsule)
        }
        .buttonStyle(.plain)
        .glassEffect(tone == .done || tone == .idle ? .regular.interactive() : .regular.tint(tone.color.opacity(0.14)).interactive(), in: .capsule)
        .simultaneousGesture(DragGesture(minimumDistance: 16).onEnded { if $0.translation.height < -16 { files.expanded = true } })
        .opacity(files.expanded ? 0 : 1)
        .accessibilityIdentifier("files-queue").accessibilityHint("展开传输队列")
    }
}

/// 手机横放时底边让给文件列表，概要放进顶栏。
struct QueuePill: View {
    let files: FilesController

    var body: some View {
        let (tone, text) = files.queue.summary
        Button { files.expanded = true } label: {
            HStack(spacing: 6) {
                Dot(color: tone.color)
                Text("队列").fontWeight(.semibold)
                Text(text).foregroundStyle(tone.color).monospacedDigit()
            }
            .font(.caption).padding(.horizontal, 6)
        }
        .accessibilityHint("展开传输队列")
    }
}

/// 从底部升起的队列。没有用系统的弹出页，因为同名文件的询问要能盖在它上面。
struct QueueDrawer: View {
    @Bindable var files: FilesController
    let wide: Bool
    @State private var show = Show.all
    @State private var pulled: CGFloat = 0
    /// 任务不多时面板只占需要的高度。
    @State private var height: CGFloat = 150

    private enum Show: Hashable { case all, open, finished }

    var body: some View {
        ZStack(alignment: wide ? .bottomTrailing : .bottom) {
            if files.expanded {
                Color.black.opacity(wide ? 0.12 : 0.35).ignoresSafeArea()
                    .onTapGesture { files.expanded = false }.accessibilityLabel("收起传输队列").accessibilityAddTraits(.isButton)
                    .transition(.opacity)
                sheet.offset(y: pulled).transition(.move(edge: .bottom))
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .bottom)
        .onChange(of: files.expanded) { pulled = 0 }
    }

    private var sheet: some View {
        let queue = files.queue
        let tasks = queue.ordered.filter { show == .all || $0.phase.finished == (show == .finished) }
        return VStack(spacing: 0) {
            VStack(spacing: 10) {
                Capsule().fill(.tertiary).frame(width: 36, height: 5).padding(.top, 8)
                HStack(spacing: 14) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text("传输队列").font(.headline)
                        Accent()
                    }
                    Picker("显示哪些任务", selection: $show) {
                        Text("全部").tag(Show.all)
                        Text("进行中" + (queue.unfinished > 0 ? " \(queue.unfinished)" : "")).tag(Show.open)
                        Text("已完成").tag(Show.finished)
                    }
                    .pickerStyle(.segmented)
                    Button("收起传输队列", systemImage: "chevron.down") { files.expanded = false }
                        .labelStyle(.iconOnly).buttonStyle(.borderless).foregroundStyle(.secondary)
                }
                .padding(.horizontal, 18).padding(.bottom, 10)
            }
            .contentShape(.rect)
            .gesture(DragGesture(coordinateSpace: .global).onChanged { pulled = max(0, $0.translation.height) }.onEnded {
                if $0.translation.height > 60 || $0.predictedEndTranslation.height > 200 { files.expanded = false } else { withAnimation(.snappy) { pulled = 0 } }
            })
            Divider()
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(spacing: 0) {
                        if tasks.isEmpty { Text("暂无任务").font(.subheadline).foregroundStyle(.secondary).frame(minHeight: 150) }
                        ForEach(tasks) { task in
                            Group { if task.phase.finished { FinishedRow(files: files, task: task) } else { OpenRow(files: files, task: task) } }.id(task.id)
                            Divider().padding(.leading, 50)
                        }
                    }
                    .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { height = $0 }
                }
                .frame(maxHeight: max(150, height)).scrollBounceBehavior(.basedOnSize)
                // 新任务排在前面，加进来时要看得到
                .onChange(of: queue.tasks.map(\.id).max()) { if let first = tasks.first { proxy.scrollTo(first.id, anchor: .top) } }
            }
            Divider()
            VStack(alignment: .leading, spacing: 9) {
                Text("已传输 \(queue.filesDone) 个文件").font(.caption).foregroundStyle(.secondary)
                HStack(spacing: 8) {
                    all("全部暂停", queue.busy) { files.pause() }
                    all("全部继续", queue.tasks.contains { $0.phase.resumable }) { files.resume() }.tint(.accentColor)
                    all("全部取消", queue.unfinished > 0) { files.cancel() }
                    all("清除完结", queue.tasks.contains { $0.phase.finished }) { files.remove() }.tint(.danger)
                }
            }
            .padding(.horizontal, 18).padding(.vertical, 12)
        }
        .frame(maxWidth: wide ? 460 : .infinity)
        .glassEffect(.regular.tint(Color(.systemBackground).opacity(0.6)), in: .rect(cornerRadius: 30))
        .containerRelativeFrame(.vertical, alignment: .bottom) { height, _ in height * (height < 480 ? 0.94 : 0.78) }
        .padding(.horizontal, wide ? 16 : 8).padding(.bottom, 4)
        .accessibilityAddTraits(.isModal)
    }

    private func all(_ title: String, _ enabled: Bool, _ action: @escaping () -> Void) -> some View {
        Button(action: action) { Text(title).lineLimit(1).minimumScaleFactor(0.8).frame(maxWidth: .infinity) }
            .buttonStyle(SoftButton(height: 36)).font(.caption.weight(.semibold)).disabled(!enabled)
    }
}

private struct OpenRow: View {
    let files: FilesController
    let task: TransferTask

    private var color: Color {
        switch task.phase {
        case .paused: .warning
        case .interrupted, .failed: .danger
        case .waiting: .secondary
        default: .accentColor
        }
    }

    var body: some View {
        // 同名文件等用户决定时速度是 0，不算卡住
        let asking = files.queue.conflict != nil && task.phase == .running && task.speed == 0
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                KindIcon(kind: task.kind)
                Text(task.name).font(.subheadline).lineLimit(1).truncationMode(.middle)
                Spacer(minLength: 4)
                HStack(spacing: 4) {
                    end(task.upload ? .local : .remote)
                    Image(systemName: "chevron.right").font(.system(size: 8, weight: .bold)).foregroundStyle(.tertiary)
                    end(task.upload ? .remote : .local)
                }
                .font(.caption).fixedSize()
                if task.phase.resumable {
                    Button("继续") { files.resume(task.id) }.buttonStyle(.borderedProminent).controlSize(.small).font(.caption.weight(.semibold))
                } else {
                    small("暂停 \(task.name)", "pause.fill") { files.pause(task.id) }
                }
                small("取消 \(task.name)", "xmark") { files.cancel(task.id) }
            }
            ProgressView(value: min(1, max(0, task.fraction))).tint(color)
            HStack(alignment: .top, spacing: 10) {
                Text(amount).foregroundStyle(.secondary).lineLimit(1)
                Spacer(minLength: 0)
                Text(asking ? "等待确认同名文件" : task.status).foregroundStyle(color).multilineTextAlignment(.trailing).lineLimit(3)
            }
            .font(.caption).monospacedDigit()
        }
        .padding(.leading, 18).padding(.trailing, 12).padding(.vertical, 9)
    }

    private var amount: String {
        guard task.total > 0 else { return "" }
        return "\(task.done.sizeText) / \(task.total.sizeText) · \(Int(task.fraction * 100))%"
            + (task.dir && task.filesTotal > 0 ? " · \(task.filesDone)/\(task.filesTotal) 个文件" : "")
    }

    private func end(_ side: Side) -> some View {
        HStack(spacing: 3) {
            Dot(color: side.accent, size: 5)
            Text(side.title).foregroundStyle(side.ink)
        }
    }
}

private func small(_ title: String, _ symbol: String, _ action: @escaping () -> Void) -> some View {
    Button(title, systemImage: symbol, action: action).labelStyle(.iconOnly).buttonStyle(.borderless)
        .font(.subheadline).foregroundStyle(.secondary).frame(width: 36, height: 36).contentShape(.rect)
}

private struct FinishedRow: View {
    let files: FilesController
    let task: TransferTask

    var body: some View {
        let done = task.phase == .done
        HStack(spacing: 6) {
            KindIcon(kind: task.kind, faded: !done)
            Text(task.name).font(.subheadline).lineLimit(1).truncationMode(.middle).foregroundStyle(done ? .primary : .secondary)
            Spacer(minLength: 4)
            if done { Image(systemName: "checkmark").font(.caption2.weight(.bold)).foregroundStyle(Color.success) }
            Text(task.status).font(.caption).foregroundStyle(done ? Color.success : .secondary)
            if done, files.locatable(task) { small("定位 \(task.name)", "folder") { files.locate(task) } }
            small("移除记录 \(task.name)", "trash") { files.remove(task.id) }
        }
        .padding(.leading, 18).padding(.trailing, 12).frame(minHeight: 52)
    }
}
