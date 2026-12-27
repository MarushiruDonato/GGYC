import SwiftUI

struct RootView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.scenePhase) private var phase
    @State private var name = ""

    var body: some View {
        @Bindable var model = model
        let session = model.session
        ZStack {
            TabView(selection: $model.page) {
                Tab("设备", systemImage: "desktopcomputer", value: Page.devices) { DevicesView() }
                Tab("连接", systemImage: "point.3.connected.trianglepath.dotted", value: Page.connect) { ConnectView() }
                Tab("诊断", systemImage: "waveform.path.ecg", value: Page.diagnostics) { DiagnosticsView() }
                Tab("设置", systemImage: "gearshape", value: Page.settings) { SettingsView() }
            }
            .tabViewStyle(.sidebarAdaptable)
            .tabBarMinimizeBehavior(.onScrollDown)
            .accessibilityHidden(session.presented)
            // 画中画要求来源图层留在窗口里，所以收起会话时只是隐藏
            if let state = session.state {
                SessionScreen(controller: session, state: state, router: session.router)
                    .opacity(session.presented ? 1 : 0)
                    .allowsHitTesting(session.presented)
                    .accessibilityHidden(!session.presented)
            }
            Toast(text: model.journal.toastText)
        }
        .overlay {
            if !model.initError.isEmpty {
                ContentUnavailableView {
                    Label("无法打开本机身份", systemImage: "exclamationmark.triangle")
                } description: { Text(model.initError) } actions: {
                    Button("重试") { Task { await model.initialize() } }.buttonStyle(.glassProminent)
                }
                .background()
            }
        }
        .fullScreenCover(isPresented: Bindable(model.files).presented) { FilesPage(files: model.files) }
        .onChange(of: model.files.presented) { model.filesCovering(model.files.presented) }
        .statusBarHidden(session.presented)
        .persistentSystemOverlays(session.presented ? .hidden : .automatic)
        .task(id: Watch(id: model.selfId, active: phase == .active && !session.presented && model.page != .diagnostics)) {
            // 设备页和连接页停留时定期查状态，会话和诊断时不打扰网络
            guard phase == .active, !session.presented, model.page != .diagnostics else { return model.pausePresence() }
            while !Task.isCancelled {
                model.checkPresence()
                try? await Task.sleep(for: .seconds(20))
            }
        }
        .sheet(isPresented: Binding { model.pair != nil } set: { if !$0 { model.hidePair() } }) { PairSheet() }
        .sheet(isPresented: Binding { model.probe != nil } set: { if !$0 { model.dismissTest() } }) { ProbeView() }
        .alert("修改名称", isPresented: Binding { model.renaming != nil } set: { if !$0 { model.renaming = nil } }, presenting: model.renaming) { device in
            TextField("名称", text: $name)
            Button("取消", role: .cancel) {}
            Button("保存") {
                let value = String(name.trimmingCharacters(in: .whitespaces).prefix(48))
                if !value.isEmpty { model.rename(device, value) }
            }
        }
        .onChange(of: model.renaming) { _, device in if let device { name = device.name } }
        .alert("取消配对？", isPresented: Binding { model.unpairing != nil } set: { if !$0 { model.unpairing = nil } }, presenting: model.unpairing) { device in
            Button("保留", role: .cancel) {}
            Button("取消配对", role: .destructive) { model.forget(device) }
        } message: { Text("「\($0.name)」将从本机移除，再次连接需要重新配对。") }
    }

    private struct Watch: Equatable {
        let id: String
        let active: Bool
    }
}
