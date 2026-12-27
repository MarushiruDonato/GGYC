import SwiftUI

private let star = Color(uiColor: UIColor(hex: 0xF59E0B))

struct KindIcon: View {
    let kind: FileKind
    var faded = false

    var body: some View {
        let (symbol, color): (String, Color) = switch kind {
        case .folder: ("folder.fill", star)
        case .image: ("photo", Color(uiColor: UIColor(hex: 0x0EA5E9)))
        case .video: ("film", .violetText)
        case .audio: ("music.note", Color(uiColor: UIColor(hex: 0xEC4899)))
        case .pdf: ("doc.richtext", .danger)
        case .text: ("doc.text", .success)
        case .archive: ("doc.zipper", Color(uiColor: UIColor(hex: 0xD97706)))
        case .app: ("app.dashed", .accentColor)
        case .other: ("doc", .secondary)
        }
        Image(systemName: symbol).foregroundStyle(color.opacity(faded ? 0.5 : 1)).frame(width: 24).accessibilityHidden(true)
    }
}

// MARK: 三种布局

/// 手机上的一栏。
struct FileBrowser: View {
    let files: FilesController
    let side: Side
    let pickers: Pickers

    var body: some View {
        let pane = files.pane(side)
        VStack(spacing: 6) {
            VStack(spacing: 6) {
                AddressBar(files: files, side: side)
                HStack(spacing: 4) {
                    Navigation(files: files, side: side)
                    PaneTools(files: files, side: side)
                    Spacer()
                    SortMenu(pane: pane)
                    MoreMenu(files: files, pane: pane, pickers: pickers)
                }
                if side == .local {
                    HStack(spacing: 8) {
                        Button(action: pickers.photos) { Label("相册选图/视频", systemImage: "photo").frame(maxWidth: .infinity) }
                        Button(action: pickers.documents) { Label("系统文件选择", systemImage: "doc").frame(maxWidth: .infinity) }
                    }
                    .buttonStyle(.bordered).buttonBorderShape(.capsule).font(.subheadline.weight(.medium))
                }
                PaneInputs(files: files, pane: pane)
            }
            .padding(.horizontal, 12)
            Divider()
            Contents(files: files, side: side, pickers: pickers) { FileRow(files: files, pane: pane, item: $0, pickers: pickers) }
        }
        .id(side)
    }
}

/// iPad 上并排的一栏。
struct FilePanel: View {
    let files: FilesController
    let side: Side
    let title: String
    let pickers: Pickers

    var body: some View {
        let pane = files.pane(side)
        VStack(spacing: 8) {
            HStack(spacing: 4) {
                Capsule().fill(side.accent).frame(width: 4, height: 16)
                Text(title).font(.headline).lineLimit(1).padding(.leading, 4)
                Spacer(minLength: 4)
                if side == .local {
                    Tool(title: "相册选图/视频", symbol: "photo", action: pickers.photos)
                    Tool(title: "系统文件选择", symbol: "doc.badge.plus", action: pickers.documents)
                }
                PaneTools(files: files, side: side)
                MoreMenu(files: files, pane: pane, pickers: pickers)
            }
            HStack(spacing: 4) {
                Navigation(files: files, side: side)
                AddressBar(files: files, side: side)
            }
            PaneInputs(files: files, pane: pane)
            VStack(spacing: 0) {
                TableHeader(files: files, pane: pane)
                Divider()
                Contents(files: files, side: side, pickers: pickers, count: false) { TableRow(files: files, pane: pane, item: $0, pickers: pickers) }
            }
            .background(Color(.systemBackground), in: .rect(cornerRadius: 14)).clipShape(.rect(cornerRadius: 14))
            if !pane.selected.isEmpty {
                SelectionDock(files: files, side: side)
            } else if let work = files.work, work.side == side {
                WorkBar(files: files, work: work)
            } else {
                Text(pane.count).font(.caption).foregroundStyle(.secondary).frame(maxWidth: .infinity, alignment: .leading).padding(.horizontal, 6)
            }
        }
        .padding(12)
        .background(.fill.quaternary, in: .rect(cornerRadius: 24))
    }
}

/// 手机横放时的一栏。只留一行工具，选中文件或输入时换成对应的一行，列表尽量高。
struct ShortPanel: View {
    let files: FilesController
    let side: Side
    let pickers: Pickers

    var body: some View {
        let pane = files.pane(side), typing = pane.naming || pane.filter != nil
        VStack(spacing: 4) {
            if typing { PaneInputs(files: files, pane: pane) }
            if !pane.selected.isEmpty {
                SelectionDock(files: files, side: side, short: true)
            } else if !typing {
                HStack(spacing: 2) {
                    Capsule().fill(side.accent).frame(width: 3, height: 18)
                    Tool(title: "上级文件夹", symbol: "arrow.up") { files.up(side) }.disabled(files.parent(side) == nil)
                    AddressBar(files: files, side: side)
                    Tool(title: "筛选", symbol: "magnifyingglass") { pane.filter = "" }.disabled(pane.path == nil)
                    MoreMenu(files: files, pane: pane, pickers: pickers, everything: true)
                }
            }
            Contents(files: files, side: side, pickers: pickers) { FileRow(files: files, pane: pane, item: $0, pickers: pickers, dense: true) }
                .background(Color(.systemBackground), in: .rect(cornerRadius: 12)).clipShape(.rect(cornerRadius: 12))
            if let work = files.work, work.side == side { WorkBar(files: files, work: work) }
        }
    }
}

// MARK: 工具

private struct Tool: View {
    let title: String
    let symbol: String
    let action: () -> Void
    var body: some View {
        Button(title, systemImage: symbol, action: action)
            .labelStyle(.iconOnly).buttonStyle(.borderless).frame(minWidth: 38, minHeight: 40).contentShape(.rect)
    }
}

private struct Navigation: View {
    let files: FilesController
    let side: Side
    var body: some View {
        Tool(title: "返回上一个文件夹", symbol: "arrow.left") { files.back(side) }.disabled(files.pane(side).history.isEmpty)
        Tool(title: "上级文件夹", symbol: "arrow.up") { files.up(side) }.disabled(files.parent(side) == nil)
    }
}

private struct PaneTools: View {
    let files: FilesController
    let side: Side
    var body: some View {
        let pane = files.pane(side)
        Tool(title: "新建文件夹", symbol: "folder.badge.plus") { pane.naming.toggle() }.disabled(pane.path == nil || !pane.folder.folders)
        Tool(title: "刷新", symbol: "arrow.clockwise") { files.refresh(side) }
        Tool(title: "筛选", symbol: "magnifyingglass") { pane.filter = pane.filter == nil ? "" : nil }.disabled(pane.path == nil)
    }
}

private struct SortMenu: View {
    let pane: Pane
    var body: some View {
        Menu { SortChoices(pane: pane) } label: {
            Label(pane.sort.key.title, systemImage: pane.sort.ascending ? "arrow.up" : "arrow.down").font(.subheadline).frame(minHeight: 40)
        }
        .accessibilityLabel("排序方式，\(pane.sort.key.title)")
    }
}

private struct SortChoices: View {
    let pane: Pane
    var body: some View {
        ForEach(SortKey.allCases, id: \.self) { key in
            Button { pane.sort = pane.sort.pick(key) } label: {
                if pane.sort.key == key {
                    Label("按\(key.title)排序", systemImage: pane.sort.ascending ? "arrow.up" : "arrow.down")
                } else {
                    Text("按\(key.title)排序")
                }
            }
        }
    }
}

/// 不针对某一项的操作。`everything` 为真时连同放不下的工具一起放进来。
private struct MoreMenu: View {
    let files: FilesController
    let pane: Pane
    let pickers: Pickers
    var everything = false

    var body: some View {
        Menu {
            if everything {
                if pane.side == .local {
                    Section {
                        Button("相册选图/视频", systemImage: "photo", action: pickers.photos)
                        Button("系统文件选择", systemImage: "doc", action: pickers.documents)
                    }
                }
                Button("返回上一个文件夹", systemImage: "arrow.left") { files.back(pane.side) }.disabled(pane.history.isEmpty)
            }
            FolderActions(files: files, pane: pane)
            Button("全选", systemImage: "checkmark.circle") { pane.selected = Set(pane.selectable.map(\.name)) }.disabled(pane.selectable.isEmpty)
            if everything { Section { SortChoices(pane: pane) } }
        } label: {
            Image(systemName: "ellipsis").frame(minWidth: 38, minHeight: 40).contentShape(.rect)
        }
        .accessibilityLabel("\(pane.side.title)的更多操作")
    }
}

/// 当前文件夹里的粘贴、新建和刷新，长按空白处也能用。
private struct FolderActions: View {
    let files: FilesController
    let pane: Pane

    var body: some View {
        if pane.path?.isEmpty == false {
            let count = files.clip?.items.count ?? 0
            Button(count > 1 ? "粘贴 (\(count))" : "粘贴", systemImage: "doc.on.clipboard") { files.paste(pane.side) }.disabled(!files.canPaste(pane.side))
            Button("新建文件夹", systemImage: "folder.badge.plus") { pane.naming = true }.disabled(!pane.folder.folders)
        }
        Button("刷新", systemImage: "arrow.clockwise") { files.refresh(pane.side) }
    }
}

private struct PaneInputs: View {
    let files: FilesController
    @Bindable var pane: Pane
    var body: some View {
        if pane.naming { NewFolder(files: files, pane: pane) }
        if pane.filter != nil {
            InputRow(symbol: "magnifyingglass", hint: "在这个文件夹里筛选", text: Binding { pane.filter ?? "" } set: { if pane.filter != nil { pane.filter = $0 } }) {
                pane.filter = nil
            }
        }
    }
}

private struct NewFolder: View {
    let files: FilesController
    let pane: Pane
    @State private var name = ""
    var body: some View {
        InputRow(symbol: "folder.badge.plus", hint: "新文件夹的名称", text: $name, confirm: "新建", close: { pane.naming = false }) { files.mkdir(pane.side, name) }
    }
}

/// 一出现就取得焦点的单行输入。
private struct InputRow: View {
    let symbol: String
    let hint: String
    @Binding var text: String
    var confirm: String?
    let close: () -> Void
    var done: () -> Void = {}
    @FocusState private var focused: Bool

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: symbol).foregroundStyle(.secondary)
            TextField(hint, text: $text).focused($focused).submitLabel(confirm == nil ? .search : .done).onSubmit(done)
                .autocorrectionDisabled().textInputAutocapitalization(.never).onKeyPress(.escape) { close(); return .handled }
            if let confirm { Button(confirm, action: done).buttonStyle(.borderless).fontWeight(.semibold) }
            Button("关闭输入", systemImage: "xmark.circle.fill", action: close).labelStyle(.iconOnly).buttonStyle(.borderless).foregroundStyle(.secondary)
        }
        .padding(.horizontal, 12).frame(minHeight: 42).background(.fill.tertiary, in: .rect(cornerRadius: 14))
        .onAppear { focused = true }
    }
}

// MARK: 地址栏

private struct AddressBar: View {
    let files: FilesController
    let side: Side
    @State private var editing = false
    @State private var text = ""
    @FocusState private var focused: Bool

    var body: some View {
        let pane = files.pane(side)
        HStack(spacing: 0) {
            places(pane.path)
            Divider().frame(height: 22)
            if editing, pane.path != nil {
                TextField("输入路径", text: $text).focused($focused).submitLabel(.go).font(.subheadline)
                    .autocorrectionDisabled().textInputAutocapitalization(.never).keyboardType(.asciiCapable).padding(.horizontal, 10)
                    .onSubmit {
                        editing = false
                        files.go(side, files.paths(side).normalize(text))
                    }
                    .onChange(of: focused) { if !focused { editing = false } }
                    .onAppear { focused = true }
            } else {
                crumbs(pane.path)
            }
            if let path = pane.path, !path.isEmpty {
                let on = files.isFavorite(side, path)
                Button(on ? "取消收藏" : "收藏这个文件夹", systemImage: on ? "star.fill" : "star") { files.toggleFavorite(side, path) }
                    .labelStyle(.iconOnly).buttonStyle(.borderless).foregroundStyle(on ? star : .secondary).frame(width: 42, height: 42)
            }
        }
        .frame(height: 42).background(.fill.tertiary, in: .rect(cornerRadius: 14))
        .onChange(of: pane.path) { editing = false }
    }

    private func crumbs(_ path: String?) -> some View {
        let all = path.map(files.paths(side).crumbs) ?? []
        return ScrollView(.horizontal) {
            HStack(spacing: 0) {
                ForEach(Array(all.enumerated()), id: \.offset) { index, crumb in
                    let last = index == all.count - 1
                    if index > 0 { Image(systemName: "chevron.right").font(.caption2).foregroundStyle(.tertiary) }
                    Button { if last { edit(path) } else { files.go(side, crumb.path) } } label: {
                        Text(crumb.label).font(.subheadline.weight(last ? .semibold : .regular)).lineLimit(1)
                            .foregroundStyle(last ? .primary : .secondary).padding(.horizontal, 7).frame(maxHeight: .infinity).contentShape(.rect)
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.horizontal, 4)
        }
        .scrollIndicators(.hidden).defaultScrollAnchor(.trailing).defaultScrollAnchor(.leading, for: .alignment)
        .id(path)
        .frame(maxWidth: .infinity).contentShape(.rect)
        // 点空白处直接输入路径
        .onTapGesture { edit(path) }
        .accessibilityAction(named: "输入路径") { edit(path) }
    }

    private func edit(_ path: String?) {
        guard let path else { return }
        text = path
        editing = true
    }

    private func places(_ current: String?) -> some View {
        let style = files.paths(side), favorites = files.favorites(side)
        return Menu {
            if !favorites.isEmpty {
                Section("收藏的文件夹") {
                    ForEach(favorites, id: \.self) { path in place(style.leaf(path), path, "star.fill", current) }
                    Menu("取消收藏", systemImage: "star.slash") {
                        ForEach(favorites, id: \.self) { path in Button(style.leaf(path)) { files.toggleFavorite(side, path) } }
                    }
                }
            }
            Section("常用位置") {
                // Mac 没有“此电脑”
                if side == .remote, files.remotePlaces.contains(where: { files.remotePaths.isDrive($0.path) }) {
                    place(RemotePaths.computer, "", "desktopcomputer", current)
                }
                ForEach(files.places(side), id: \.self) { place($0.label, $0.path, "folder", current) }
            }
        } label: {
            HStack(spacing: 4) {
                Image(systemName: "folder.fill").foregroundStyle(star)
                Image(systemName: "chevron.down").font(.caption2.weight(.bold)).foregroundStyle(.secondary)
            }
            .padding(.horizontal, 11).frame(height: 42).contentShape(.rect)
        }
        .accessibilityLabel("收藏和常用位置")
    }

    private func place(_ label: String, _ path: String, _ symbol: String, _ current: String?) -> some View {
        Button { files.go(side, path) } label: {
            Label(label, systemImage: current.map { files.paths(side).same($0, path) } == true ? "checkmark" : symbol)
            if side == .remote, !path.isEmpty { Text(path) }
        }
    }
}

// MARK: 列表

/// 列表，以及打不开、空文件夹、断线时的说明。
private struct Contents<Row: View>: View {
    let files: FilesController
    let side: Side
    let pickers: Pickers
    var count = true
    @ViewBuilder let row: (FileItem) -> Row
    @State private var slow = false

    var body: some View {
        let pane = files.pane(side)
        ZStack(alignment: .top) {
            if pane.path == nil { blank(pane) } else { list(pane) }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        // 很快就能打开时不闪一下
        .task(id: pane.loading) {
            slow = false
            guard pane.loading, (try? await Task.sleep(for: .milliseconds(300))) != nil else { return }
            slow = true
        }
    }

    @ViewBuilder private func blank(_ pane: Pane) -> some View {
        if side == .remote, case .lost(let reason, _) = files.link {
            ContentUnavailableView { Label("连接中断", systemImage: "wifi.exclamationmark") } description: { Text(reason) } actions: {
                Button("重新连接", systemImage: "arrow.clockwise") { files.reconnect() }.buttonStyle(.glassProminent)
            }
        } else if !pane.error.isEmpty {
            ContentUnavailableView { Label("打不开这个文件夹", systemImage: "exclamationmark.triangle") } description: { Text(pane.error) } actions: {
                Button("重试", systemImage: "arrow.clockwise") { files.refresh(side) }.buttonStyle(.glass)
            }
        } else {
            VStack(spacing: 14) {
                ProgressView().controlSize(.large)
                Text(waiting).font(.subheadline).foregroundStyle(.secondary)
            }
            .frame(maxHeight: .infinity)
        }
    }

    private var waiting: String {
        if side == .remote, case .connecting(let text) = files.link { text } else { "正在读取…" }
    }

    private func list(_ pane: Pane) -> some View {
        ScrollViewReader { proxy in
            List {
                if side == .remote, case .lost(let reason, let retrying) = files.link {
                    VStack(alignment: .leading, spacing: 8) {
                        Text(reason.isEmpty ? "连接中断" : reason).font(.subheadline).foregroundStyle(Color.danger)
                        Button(retrying ? "立即重连" : "重新连接", systemImage: "arrow.clockwise") { files.reconnect() }.buttonStyle(.bordered).controlSize(.small)
                    }
                    .listRowBackground(Color.danger.opacity(0.08))
                }
                ForEach(pane.shown) { item in
                    row(item).listRowInsets(EdgeInsets()).listRowBackground(background(pane, item)).id(item.id)
                }
                footer(pane).frame(maxWidth: .infinity, minHeight: 60).contentShape(.rect)
                    .contextMenu { FolderActions(files: files, pane: pane) }
                    .listRowSeparator(.hidden, edges: .bottom).listRowBackground(Color.clear)
            }
            .listStyle(.plain).scrollContentBackground(.hidden).environment(\.defaultMinListRowHeight, 40)
            .id(pane.visit)
            .refreshable {
                files.refresh(side)
                await pane.job?.value
            }
            .onChange(of: pane.highlight, initial: true) {
                if let name = pane.highlight, pane.shown.contains(where: { $0.name == name }) { proxy.scrollTo(name, anchor: .center) }
            }
        }
        .overlay(alignment: .top) { if slow { ProgressView().padding(10).glassEffect(.regular, in: .circle).padding(.top, 10) } }
    }

    private func footer(_ pane: Pane) -> some View {
        let text = pane.folder.items.isEmpty ? "此文件夹为空" : pane.shown.isEmpty ? "没有匹配的文件" : count ? pane.count : ""
        return Text(text).font(.caption).foregroundStyle(.secondary)
    }

    private func background(_ pane: Pane, _ item: FileItem) -> Color {
        if pane.selected.contains(item.name) { return .accentColor.opacity(0.1) }
        return item.name == pane.highlight ? Color.warning.opacity(0.14) : .clear
    }
}

/// 长按弹出的菜单。内容和电脑端的右键菜单一致，本机的文件另外可以打开和分享。
private struct ItemMenu: View {
    let files: FilesController
    let pane: Pane
    let item: FileItem
    let pickers: Pickers

    var body: some View {
        let side = pane.side, targets = pane.targets(item), one = targets.count == 1
        if side == .local, let dir = pane.path, targets.contains(where: { !$0.dir }) {
            let chosen = targets.map { URL(filePath: dir).appending(path: $0.name) }
            Section {
                if one { Button("打开", systemImage: "eye") { pickers.open(chosen[0]) } }
                // 别的应用收不了文件夹
                Button(one ? "分享" : "分享 (\(targets.count))", systemImage: "square.and.arrow.up") { pickers.share(chosen) }
                    .disabled(targets.contains(where: \.dir))
            }
        }
        if !targets.isEmpty { Button("复制", systemImage: "doc.on.doc") { files.copy(side, targets) } }
        if item.dir, targets.count <= 1 {
            Button("粘贴到此文件夹", systemImage: "doc.on.clipboard") { files.paste(side, into: item) }.disabled(!files.canPaste(side, into: item))
        }
        if !targets.isEmpty {
            let editable = pane.folder.editable(targets)
            Button("重命名", systemImage: "pencil") { files.askRename(side, targets[0]) }.disabled(!editable || !one)
            Section {
                Button(one ? "删除" : "删除 (\(targets.count))", systemImage: "trash", role: .destructive) { files.askDelete(side, targets) }.disabled(!editable)
            }
        }
    }
}

/// 点文件夹进入，点文件勾选，长按弹出菜单。
private struct RowActions: ViewModifier {
    let files: FilesController
    let pane: Pane
    let item: FileItem
    let pickers: Pickers

    func body(content: Content) -> some View {
        content.contentShape(.rect)
            .onTapGesture { if item.dir { files.enter(pane.side, item) } else { pane.toggle(item) } }
            .contextMenu { ItemMenu(files: files, pane: pane, item: item, pickers: pickers) }
            .accessibilityElement(children: .combine).accessibilityAddTraits(.isButton)
    }
}

private struct Check: View {
    let on: Bool
    let label: String
    let change: () -> Void
    var body: some View {
        Button(label, systemImage: on ? "checkmark.circle.fill" : "circle", action: change)
            .labelStyle(.iconOnly).buttonStyle(.borderless).font(.title3).foregroundStyle(on ? Color.accentColor : .secondary.opacity(0.6))
            .frame(width: 42, height: 40).accessibilityAddTraits(on ? .isSelected : [])
    }
}

private struct FileRow: View {
    let files: FilesController
    let pane: Pane
    let item: FileItem
    let pickers: Pickers
    var dense = false

    var body: some View {
        HStack(spacing: 0) {
            if item.path == nil {
                Check(on: pane.selected.contains(item.name), label: "选择 \(item.name)") { pane.toggle(item) }.padding(.leading, 4)
            } else {
                Spacer().frame(width: 16)
            }
            HStack(spacing: 10) {
                KindIcon(kind: item.kind, faded: item.dim).font(.title3)
                VStack(alignment: .leading, spacing: 2) {
                    Text(item.name).font(.subheadline.weight(item.dir ? .semibold : .regular)).lineLimit(1).truncationMode(.middle)
                        .foregroundStyle(item.dim ? .secondary : .primary)
                    Text(detail).font(.caption).foregroundStyle(.secondary).monospacedDigit().lineLimit(1)
                }
                Spacer(minLength: 4)
                if item.dir { Image(systemName: "chevron.right").font(.footnote.weight(.semibold)).foregroundStyle(.tertiary).padding(.trailing, 16) }
            }
            .frame(minHeight: dense ? 46 : 56)
            .modifier(RowActions(files: files, pane: pane, item: item, pickers: pickers))
            if !item.dir {
                Button(pane.side == .local ? "发送 \(item.name)" : "下载 \(item.name)", systemImage: pane.side == .local ? "arrow.up" : "arrow.down") {
                    files.transfer(pane.side, [item])
                }
                .labelStyle(.iconOnly).buttonStyle(.bordered).buttonBorderShape(.circle).controlSize(dense ? .mini : .small).padding(.trailing, 12)
            }
        }
    }

    private var detail: String {
        let size = item.path != nil ? "磁盘" : item.dir ? (item.locked ? "文件夹 · 只读" : "文件夹") : item.size.sizeText
        return item.mtime > 0 ? "\(item.mtime.fileTime()) · \(size)" : size
    }
}

// MARK: iPad 上的表格

private struct TableHeader: View {
    let files: FilesController
    let pane: Pane
    @State private var start: (date: Double, size: Double)?

    var body: some View {
        let (date, size) = files.columns(pane.side)
        let items = pane.selectable, all = !items.isEmpty && items.allSatisfy { pane.selected.contains($0.name) }
        HStack(spacing: 0) {
            Check(on: all, label: "全选") { pane.selected = all ? [] : Set(items.map(\.name)) }
            title(.name, "名称").frame(maxWidth: .infinity, alignment: .leading)
            handle("调整名称列宽") { ($0.date - $1, $0.size) }
            title(.modified, "修改日期").frame(width: date - 12, alignment: .leading)
            handle("调整日期列宽") { ($0.date + $1, $0.size - $1) }
            title(.size, "大小").frame(width: size - 12, alignment: .trailing)
            Spacer().frame(width: 12)
        }
        .frame(height: 40).background(.fill.quaternary)
    }

    private func title(_ key: SortKey, _ text: String) -> some View {
        let active = pane.sort.key == key
        return Button { pane.sort = pane.sort.pick(key) } label: {
            Text(text + (!active ? "" : pane.sort.ascending ? " ↑" : " ↓")).font(.caption).lineLimit(1)
                .foregroundStyle(active ? .primary : .secondary).frame(maxHeight: .infinity).contentShape(.rect)
        }
        .buttonStyle(.plain).accessibilityHint("按\(text)排序")
    }

    private func handle(_ label: String, _ move: @escaping ((date: Double, size: Double), Double) -> (Double, Double)) -> some View {
        Rectangle().fill(.tertiary).frame(width: 1, height: 16).frame(width: 12, height: 40, alignment: .leading).contentShape(.rect)
            .gesture(DragGesture(minimumDistance: 1, coordinateSpace: .global).onChanged { drag in
                let from = start ?? files.columns(pane.side)
                start = from
                let (date, size) = move(from, drag.translation.width)
                files.resize(pane.side, date: date, size: size)
            }.onEnded { _ in
                start = nil
                files.saveColumns(pane.side)
            })
            .accessibilityLabel(label)
    }
}

private struct TableRow: View {
    let files: FilesController
    let pane: Pane
    let item: FileItem
    let pickers: Pickers
    @State private var hovered = false

    var body: some View {
        let (date, size) = files.columns(pane.side)
        HStack(spacing: 0) {
            if item.path == nil {
                Check(on: pane.selected.contains(item.name), label: "选择 \(item.name)") { pane.toggle(item) }
            } else {
                Spacer().frame(width: 16)
            }
            HStack(spacing: 6) {
                KindIcon(kind: item.kind, faded: item.dim)
                Text(item.name).font(.subheadline).lineLimit(1).truncationMode(.middle).foregroundStyle(item.dim ? .secondary : .primary)
                Spacer(minLength: 6)
                if !hovered || item.path != nil {
                    Text(item.mtime > 0 ? item.mtime.fileTime() : "").frame(width: date - 6, alignment: .leading)
                    Text(item.dir ? "—" : item.size.sizeText).frame(width: size - 6, alignment: .trailing)
                }
            }
            .font(.caption).monospacedDigit().lineLimit(1).foregroundStyle(.secondary)
            .frame(minHeight: 46)
            .modifier(RowActions(files: files, pane: pane, item: item, pickers: pickers))
            // 接了触控板或鼠标时，指到哪一行就能直接传
            if hovered, item.path == nil {
                Button(pane.side == .local ? "发送 →" : "← 下载") { files.transfer(pane.side, [item]) }.buttonStyle(.bordered).controlSize(.small)
            }
            Spacer().frame(width: 12)
        }
        .onHover { hovered = $0 }
    }
}
