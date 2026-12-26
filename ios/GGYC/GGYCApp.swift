import SwiftUI

final class AppDelegate: NSObject, UIApplicationDelegate {
    func application(
        _ application: UIApplication, supportedInterfaceOrientationsFor window: UIWindow?
    ) -> UIInterfaceOrientationMask {
        Orientation.mask ?? (UIDevice.current.userInterfaceIdiom == .pad ? .all : .allButUpsideDown)
    }
}

@main
struct GGYCApp: App {
    @UIApplicationDelegateAdaptor private var delegate: AppDelegate
    @Environment(\.scenePhase) private var phase
    @State private var model = AppModel()

    var body: some Scene {
        WindowGroup {
            RootView().environment(model).task {
                await model.initialize()
                #if DEBUG
                DebugLaunch.apply(model)
                #endif
            }
        }
        .onChange(of: phase) { _, phase in
            // 下拉通知中心等只是失去焦点，仍算在前台
            if phase == .active { model.setForeground(true) }
            if phase == .background { model.setForeground(false) }
        }
    }
}
