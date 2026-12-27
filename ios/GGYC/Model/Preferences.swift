import UIKit

struct Preferences {
    private let data: UserDefaults

    init(_ data: UserDefaults = .standard) { self.data = data }

    private func choice<T: Choice>(_ key: String, _ fallback: T) -> T {
        data.string(forKey: key).flatMap { T(rawValue: $0) } ?? fallback
    }
    private func flag(_ key: String, _ fallback: Bool = true) -> Bool { data.object(forKey: key) as? Bool ?? fallback }
    private func json(_ key: String) -> JSON? { data.string(forKey: key).map(JSON.init(text:)) }

    func settings() -> Settings {
        var s = Settings(name: data.string(forKey: "name") ?? UIDevice.current.name)
        s.preset = preset(nil) ?? Preset()
        s.mode = choice("mode", s.mode)
        s.sensitivity = min(3, max(0.5, data.object(forKey: "sensitivity") as? Double ?? 1))
        s.natural = flag("natural")
        s.pinchZoom = flag("pinchZoom")
        s.vibrate = flag("vibrate")
        s.keyHaptics = flag("keyHaptics")
        s.dock = choice("dock", s.dock)
        s.hardwareInput = flag("hardwareInput")
        s.scale = choice("scale", s.scale)
        s.stayAwake = flag("stayAwake")
        s.autoPip = flag("autoPip")
        s.idleMinutes = data.integer(forKey: "idle")
        return s
    }

    func save(_ s: Settings) {
        let values: [String: Any] = [
            "name": s.name, "preset": JSON.encode(s.preset.json), "mode": s.mode.rawValue, "sensitivity": s.sensitivity,
            "natural": s.natural, "pinchZoom": s.pinchZoom, "vibrate": s.vibrate, "keyHaptics": s.keyHaptics,
            "dock": s.dock.rawValue, "hardwareInput": s.hardwareInput, "scale": s.scale.rawValue,
            "stayAwake": s.stayAwake, "autoPip": s.autoPip, "idle": s.idleMinutes,
        ]
        for (key, value) in values { data.set(value, forKey: key) }
    }

    func preset(_ id: String?) -> Preset? { json(id.map { "preset/\($0)" } ?? "preset").map(Preset.init) }
    func savePreset(_ id: String, _ value: Preset) { data.set(JSON.encode(value.json), forKey: "preset/\(id)") }

    func lastLink(_ id: String) -> LastLink? {
        json("last/\(id)").map { LastLink(route: $0.text("route"), rtt: $0.number("rtt"), rounds: $0.int("rounds")) }
    }
    func saveLink(_ id: String, _ link: LastLink) {
        data.set(JSON.encode(["route": link.route, "rtt": link.rtt ?? NSNull(), "rounds": link.rounds]), forKey: "last/\(id)")
    }

    /// 收藏的文件夹。远端的按设备记，`id` 为空是本机的。本机的只存应用文件夹里的相对位置，更新应用后绝对路径会变。
    func favorites(_ id: String?) -> [String] {
        let saved = data.stringArray(forKey: id.map { "favorites/\($0)" } ?? "favorites") ?? []
        return id == nil ? saved.map { Storage.root + $0 } : saved
    }
    func saveFavorites(_ id: String?, _ paths: [String]) {
        data.set(id == nil ? paths.map { String($0.dropFirst(Storage.root.count)) } : paths, forKey: id.map { "favorites/\($0)" } ?? "favorites")
    }

    func columns(_ side: Side) -> [Double]? { data.array(forKey: "columns/\(side.rawValue)") as? [Double] }
    func saveColumns(_ side: Side, _ widths: [Double]) { data.set(widths, forKey: "columns/\(side.rawValue)") }

    /// 应用文件夹上次所在的位置。
    var home: String {
        get { data.string(forKey: "home") ?? "" }
        nonmutating set { data.set(newValue, forKey: "home") }
    }

    func clear(_ id: String) {
        data.removeObject(forKey: "favorites/\(id)")
        data.removeObject(forKey: "preset/\(id)")
        data.removeObject(forKey: "last/\(id)")
    }
}
