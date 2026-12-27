import PhotosUI
import QuickLook
import SwiftUI

extension Side {
    /// 青色是本机，紫色是远端。
    var accent: Color { self == .local ? .brandCyan : .brandViolet }
    var ink: Color { self == .local ? Color(0x0E7490, dark: 0x22D3EE) : .violetText }
    var title: String { self == .local ? "本机" : "远端" }
}

struct Dot: View {
    let color: Color
    var size: CGFloat = 7
    var body: some View { Circle().fill(color).frame(width: size, height: size) }
}

/// 需要系统界面配合的操作。
struct Pickers {
    let photos: () -> Void
    let documents: () -> Void
    let open: (URL) -> Void
    let share: ([URL]) -> Void
}

/// 窄屏左右切换两端，宽度够时并排。队列贴在底边，手机横放时收进顶栏。
struct FilesPage: View {
    @Bindable var files: FilesController
    @State private var size = CGSize.zero
    @State private var choosingPhotos = false
    @State private var photos: [PhotosPickerItem] = []
    @State private var choosingDocuments = false
    @State private var opened: URL?
    @State private var shared: Shared?
    @State private var leaving = false

    private struct Shared: Identifiable {
        let id = UUID()
        let files: [URL]
    }

    private var device: String { files.device?.name ?? "" }
    private var wide: Bool { size.width >= 600 }
    /// 手机横放，高度很紧。
    private var short: Bool { wide && size.height < 480 }
    private var choosing: Bool { !wide && !files.pane(files.side).selected.isEmpty }

    private var pickers: Pickers {
        Pickers(photos: { choosingPhotos = true }, documents: { choosingDocuments = true }, open: { file in
            hand([file]) { opened = file }
        }, share: { list in
            hand(list) { shared = Shared(files: list) }
        })
    }

    /// 把文件交给系统界面。
    private func hand(_ list: [URL], _ act: () -> Void) {
        if let missing = list.first(where: { !FileManager.default.fileExists(atPath: $0.path(percentEncoded: false)) }) {
            files.refresh(.local)
            return files.say("找不到“\(missing.lastPathComponent)”，可能已被移动或删除")
        }
        act()
    }

    private func leave() {
        if files.busy { leaving = true } else { files.close() }
    }

    var body: some View {
        ZStack {
            NavigationStack {
                content
                    .background(Color("Canvas"))
                    .navigationTitle("文件传输").navigationBarTitleDisplayMode(.inline)
                    .toolbar { bar }
            }
            // 底下的内容在卡片出现时不能再点
            .accessibilityHidden(covered)
            QueueDrawer(files: files, wide: wide)
            notice
            cards
        }
        // 用整个窗口判断布局，弹出键盘时不切换
        .background { Color.clear.ignoresSafeArea(.keyboard).onGeometryChange(for: CGSize.self) { $0.size } action: { size = $0 } }
        .animation(.snappy(duration: 0.28), value: files.expanded)
        .animation(.snappy(duration: 0.22), value: files.ask)
        .animation(.snappy(duration: 0.22), value: files.queue.conflict)
        .animation(.snappy(duration: 0.22), value: leaving)
        .photosPicker(isPresented: $choosingPhotos, selection: $photos, matching: .any(of: [.images, .videos]), preferredItemEncoding: .current)
        .onChange(of: photos) {
            guard !photos.isEmpty else { return }
            files.sendPicked(photos)
            photos = []
        }
        .sheet(isPresented: $choosingDocuments) { DocumentPicker { files.sendPicked($0) }.ignoresSafeArea() }
        .sheet(item: $shared) { ShareSheet(files: $0.files).presentationDetents([.medium, .large]).ignoresSafeArea() }
        .quickLookPreview($opened)
        // 预览里可以标注，回来时大小和时间可能变了
        .onChange(of: opened) { if opened == nil, files.device != nil { files.refresh(.local) } }
        .onChange(of: files.busy) { if !files.busy, leaving { leaving = false } }
    }

    private var covered: Bool { files.expanded || files.ask != nil || files.queue.conflict != nil || leaving }

    @ToolbarContentBuilder private var bar: some ToolbarContent {
        ToolbarItem(placement: .topBarLeading) {
            Button("关闭文件传输", systemImage: "xmark", action: leave).accessibilityIdentifier("files-close")
        }
        if wide {
            ToolbarItem(placement: .principal) {
                HStack(spacing: 8) {
                    Text(Storage.device)
                    Accent()
                    Text(device).lineLimit(1)
                    LinkPill(files: files)
                }
                .font(.subheadline.weight(.semibold))
            }
        } else {
            ToolbarItem(placement: .principal) {
                VStack(spacing: 3) {
                    Text("文件传输").font(.headline)
                    Accent()
                }
            }
            ToolbarItem(placement: .topBarTrailing) { LinkPill(files: files) }.sharedBackgroundVisibility(.hidden)
        }
        if short { ToolbarItem(placement: .topBarTrailing) { QueuePill(files: files) } }
    }

    @ViewBuilder private var content: some View {
        if wide {
            HStack(spacing: short ? 8 : 12) {
                ForEach([Side.local, .remote], id: \.self) { side in
                    if short {
                        ShortPanel(files: files, side: side, pickers: pickers)
                    } else {
                        FilePanel(files: files, side: side, title: "\(side.title) · \(side == .local ? Storage.device : device)", pickers: pickers)
                    }
                }
            }
            .padding(.horizontal, short ? 4 : 12).padding(.top, short ? 2 : 8)
            .safeAreaInset(edge: .bottom, spacing: 8) {
                if !short { QueueBar(files: files).frame(maxWidth: 380).frame(maxWidth: .infinity, alignment: .trailing).padding(.horizontal, 16) }
            }
        } else {
            VStack(spacing: 8) {
                Picker("查看哪一侧", selection: $files.side) {
                    Text("远端 · \(device)").tag(Side.remote)
                    Text("本机 · \(Storage.device)").tag(Side.local)
                }
                .pickerStyle(.segmented).padding(.horizontal, 12).padding(.top, 4)
                FileBrowser(files: files, side: files.side, pickers: pickers)
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                VStack(spacing: 8) {
                    if choosing {
                        SelectionDock(files: files, side: files.side)
                    } else {
                        if let work = files.work { WorkBar(files: files, work: work) }
                        QueueBar(files: files)
                    }
                }
                .padding(.horizontal, 12).padding(.vertical, 6)
                .animation(.snappy(duration: 0.22), value: choosing)
            }
        }
    }

    @ViewBuilder private var notice: some View {
        ZStack {
            if !files.message.isEmpty {
                Text(files.message).font(.subheadline.weight(.medium)).multilineTextAlignment(.center)
                    .padding(.horizontal, 16).padding(.vertical, 10)
                    .glassEffect(.regular, in: .rect(cornerRadius: 20)).padding(.horizontal, 20)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
            }
        }
        .frame(maxWidth: 560, maxHeight: .infinity, alignment: .bottom)
        .padding(.bottom, short ? 12 : choosing ? 84 : 72)
        .animation(.snappy, value: files.message)
        .allowsHitTesting(false)
    }

    @ViewBuilder private var cards: some View {
        if leaving {
            Card(dismiss: { leaving = false }) { LeaveCard(files: files) { leaving = false } }
        } else if let conflict = files.queue.conflict {
            Card(dismiss: { files.resolve(conflict, "skip", always: false) }) { ConflictCard(files: files, conflict: conflict).id(conflict.id) }
        } else if let ask = files.ask {
            Card(dismiss: { files.ask = nil }) {
                switch ask {
                case .rename(let side, let dir, let item): RenameCard(files: files, side: side, dir: dir, item: item)
                case .delete(let side, let dir, let items): DeleteCard(files: files, side: side, dir: dir, items: items, device: device)
                }
            }
        }
    }
}

struct LinkPill: View {
    let files: FilesController

    var body: some View {
        let (text, color) = look
        Button { files.reconnect() } label: {
            HStack(spacing: 5) {
                Dot(color: color)
                Text(text).monospacedDigit()
            }
            .font(.caption.weight(files.link.lost ? .bold : .medium)).foregroundStyle(color)
            .padding(.horizontal, 10).padding(.vertical, 6).background(color.opacity(0.12), in: .capsule)
        }
        .buttonStyle(.plain).allowsHitTesting(files.link.lost).fixedSize()
        .accessibilityHint(files.link.lost ? "重新连接" : "")
    }

    private var look: (String, Color) {
        switch files.link {
        case .connecting: return ("正在连接", .accentColor)
        case .lost: return ("连接中断", .danger)
        case .connected:
            let speeds = [("↓", files.queue.down), ("↑", files.queue.up)].filter { $0.1 > 0 }.map { "\($0.0) \($0.1.sizeText)/s" }
            return speeds.isEmpty ? ("已连接", .success) : (speeds.joined(separator: "  "), .accentColor)
        }
    }
}

/// 选中文件后的操作条。
struct SelectionDock: View {
    let files: FilesController
    let side: Side
    var short = false

    var body: some View {
        let pane = files.pane(side), chosen = pane.chosen, target = files.pane(side.other)
        let size = chosen.filter { !$0.dir }.reduce(Int64(0)) { $0 + $1.size }
        HStack(spacing: 6) {
            VStack(alignment: .leading, spacing: 2) {
                Text("已选 \(chosen.count) 项" + (size > 0 ? " · \(size.sizeText)" : "")).font(.subheadline.weight(.semibold))
                Text("→ \(target.side.title) " + (target.path.map { files.paths(target.side).leaf($0) } ?? "未选择文件夹"))
                    .font(.caption).foregroundStyle(.secondary)
            }
            .lineLimit(1)
            Spacer(minLength: 4)
            Button("取消") { pane.selected = [] }.buttonStyle(.borderless).foregroundStyle(.secondary).padding(.horizontal, 6)
            Button(side == .local ? "发送" : "下载") { files.transfer(side, chosen) }
                .buttonStyle(.glassProminent).accessibilityIdentifier("files-transfer")
        }
        .padding(.leading, 18).padding(.trailing, 8).padding(.vertical, short ? 3 : 7)
        .glassEffect(.regular.tint(.accentColor.opacity(0.12)), in: .capsule)
    }
}

/// 正在复制、删除时的进度。
struct WorkBar: View {
    let files: FilesController
    let work: Work

    var body: some View {
        HStack(spacing: 10) {
            ProgressView()
            Text(work.label).font(.subheadline).lineLimit(1)
            Spacer(minLength: 0)
            if work.stopped != nil { Button("停止") { files.stopWork() }.buttonStyle(.borderless) }
        }
        .padding(.horizontal, 18).frame(minHeight: 46).glassEffect(.regular, in: .capsule)
    }
}

// MARK: 居中的卡片

private struct Card<Content: View>: View {
    let dismiss: () -> Void
    @ViewBuilder let content: Content

    var body: some View {
        ZStack {
            Color.black.opacity(0.3).ignoresSafeArea().onTapGesture(perform: dismiss).accessibilityHidden(true)
            ScrollView {
                VStack(alignment: .leading, spacing: 14) { content }.padding(20)
            }
            .scrollBounceBehavior(.basedOnSize).fixedSize(horizontal: false, vertical: true)
            .frame(maxWidth: 420)
            .glassEffect(.regular.tint(Color(.systemBackground).opacity(0.55)), in: .rect(cornerRadius: 28))
            .padding(20)
            .accessibilityAddTraits(.isModal)
        }
        .transition(.opacity)
    }
}

/// 玻璃面板上的次要按钮。系统自带的样式在浅色玻璃上几乎看不出边界。
struct SoftButton: ButtonStyle {
    var height: CGFloat = 50
    @Environment(\.isEnabled) private var enabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label.padding(.horizontal, 10).frame(minHeight: height)
            .foregroundStyle(.tint).background(.tint.opacity(configuration.isPressed ? 0.24 : 0.12), in: .capsule)
            .opacity(enabled ? 1 : 0.4).contentShape(.capsule)
    }
}

private struct CardButton: View {
    let title: String
    var prominent = false
    var tint: Color?
    let action: () -> Void

    var body: some View {
        let label = Text(title).fontWeight(.semibold).lineLimit(1).minimumScaleFactor(0.8).frame(maxWidth: .infinity)
        if prominent {
            Button(action: action) { label }.buttonStyle(.borderedProminent).tint(tint)
        } else {
            Button(action: action) { label }.buttonStyle(SoftButton())
        }
    }
}

private struct ConflictCard: View {
    let files: FilesController
    let conflict: Conflict
    @State private var always = false

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            Text("目标目录已有同名文件").font(.headline)
            Accent()
        }
        Label { Text(conflict.rel.replacing("\\", with: "/")).lineLimit(3) } icon: { KindIcon(kind: FileKind(name: conflict.rel)) }.font(.subheadline)
        HStack(spacing: 8) {
            stamp(conflict.upload ? "本机源文件" : "远端源文件", conflict.source)
            stamp("目标已有文件", conflict.existing)
        }
        Toggle("本次会话均按此方式处理", isOn: $always).font(.subheadline)
        HStack(spacing: 8) {
            CardButton(title: "跳过") { files.resolve(conflict, "skip", always: always) }
            CardButton(title: "保留两者") { files.resolve(conflict, "keep_both", always: always) }
            CardButton(title: "覆盖文件", prominent: true) { files.resolve(conflict, "overwrite", always: always) }
        }
        .controlSize(.large).font(.subheadline)
    }

    private func stamp(_ title: String, _ stamp: FileStamp) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title).font(.caption).foregroundStyle(.secondary)
            Text(stamp.size.sizeText).font(.subheadline.weight(.semibold))
            Text(stamp.mtime.fileTime()).font(.caption).foregroundStyle(.secondary)
        }
        .monospacedDigit().padding(10).frame(maxWidth: .infinity, alignment: .leading)
        .background(.fill.tertiary, in: .rect(cornerRadius: 14))
    }
}

private struct RenameCard: View {
    let files: FilesController
    let side: Side
    let dir: String
    let item: FileItem
    @State private var name = ""
    @State private var selection: TextSelection?
    @FocusState private var focused: Bool

    var body: some View {
        let problem = name == item.name ? nil : nameProblem(name)
        Text("重命名").font(.headline)
        HStack(spacing: 10) {
            KindIcon(kind: item.kind)
            TextField("新名称", text: $name, selection: $selection)
                .focused($focused).submitLabel(.done).onSubmit(save)
                .autocorrectionDisabled().textInputAutocapitalization(.never)
        }
        .padding(12).background(.fill.tertiary, in: .rect(cornerRadius: 14))
        // 卡片会挡住底部的提示，名字的问题直接写在这里
        if let text = problem ?? (files.message.isEmpty ? nil : files.message) {
            Text(text).font(.footnote).foregroundStyle(Color.danger)
        }
        HStack(spacing: 8) {
            CardButton(title: "取消") { files.ask = nil }
            CardButton(title: "确定", prominent: true, action: save).disabled(problem != nil)
        }
        .controlSize(.large)
        .onAppear {
            name = item.name
            focused = true
            // 先选中不含扩展名的部分，直接输入就能换掉
            Task { selection = TextSelection(range: name.startIndex..<(name.index(name.startIndex, offsetBy: item.stem.count))) }
        }
    }

    private func save() { files.rename(side, dir, item, to: name) }
}

private struct DeleteCard: View {
    let files: FilesController
    let side: Side
    let dir: String
    let items: [FileItem]
    let device: String

    var body: some View {
        Text(items.count > 1 ? "确认删除这 \(items.count) 个项目？" : items[0].dir ? "确认删除此文件夹？" : "确认删除此文件？").font(.headline)
        HStack(spacing: 7) {
            Dot(color: side.accent)
            Text(side == .local ? "本机" : "远端 · \(device)").fontWeight(.semibold)
            Text(files.paths(side).leaf(dir)).foregroundStyle(.secondary)
        }
        .font(.subheadline).lineLimit(1)
        VStack(alignment: .leading, spacing: 9) {
            ForEach(items.prefix(3)) { item in
                HStack(spacing: 8) {
                    KindIcon(kind: item.kind)
                    Text(item.name).lineLimit(1).truncationMode(.middle)
                    Spacer(minLength: 4)
                    Text(item.dir ? "文件夹" : item.size.sizeText).foregroundStyle(.secondary).font(.caption)
                }
            }
            if items.count > 3 { Text("等共 \(items.count) 项").font(.caption).foregroundStyle(.secondary) }
        }
        .font(.subheadline).padding(12).background(.fill.tertiary, in: .rect(cornerRadius: 14))
        if items.contains(where: \.dir) { Text("包含文件夹，里面的所有文件也会一并删除。").font(.footnote).foregroundStyle(Color.warning) }
        Text("删除后不能恢复，也不进回收站。").font(.footnote).foregroundStyle(.secondary)
        HStack(spacing: 8) {
            CardButton(title: "取消") { files.ask = nil }
            CardButton(title: "确认删除", prominent: true, tint: Color(uiColor: UIColor(hex: 0xE11D48))) { files.delete(side, dir, items) }
        }
        .controlSize(.large)
    }
}

private struct LeaveCard: View {
    let files: FilesController
    let stay: () -> Void

    var body: some View {
        Text("关闭文件传输").font(.headline)
        Text(text).font(.subheadline).foregroundStyle(.secondary)
        HStack(spacing: 8) {
            CardButton(title: "继续传输", action: stay)
            CardButton(title: "暂停并关闭", prominent: true) {
                stay()
                files.close()
            }
        }
        .controlSize(.large)
    }

    private var text: String {
        if let work = files.work { return work.label + (work.stopped != nil ? "关闭后会停下，已经复制好的留着。" : "关闭后不再等待结果。") }
        return files.queue.unfinished == 0 ? "任务都已经完成了。"
            : "还有 \(files.queue.unfinished) 个任务没传完，关闭后会暂停，下次打开可以继续。只是切到别的应用时会接着传。"
    }
}

// MARK: 系统界面

/// 系统的文件选择器。选中的文件会先复制一份给我们，iCloud 里的也会先下载好。
private struct DocumentPicker: UIViewControllerRepresentable {
    let done: ([URL]) -> Void

    func makeUIViewController(context: Context) -> UIDocumentPickerViewController {
        let picker = UIDocumentPickerViewController(forOpeningContentTypes: [.item], asCopy: true)
        picker.allowsMultipleSelection = true
        picker.delegate = context.coordinator
        return picker
    }
    func updateUIViewController(_ picker: UIDocumentPickerViewController, context: Context) {}
    func makeCoordinator() -> Coordinator { Coordinator(done: done) }

    final class Coordinator: NSObject, UIDocumentPickerDelegate {
        let done: ([URL]) -> Void
        init(done: @escaping ([URL]) -> Void) { self.done = done }
        func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) { done(urls) }
    }
}

private struct ShareSheet: UIViewControllerRepresentable {
    let files: [URL]
    func makeUIViewController(context: Context) -> UIActivityViewController {
        UIActivityViewController(activityItems: files, applicationActivities: nil)
    }
    func updateUIViewController(_ sheet: UIActivityViewController, context: Context) {}
}
