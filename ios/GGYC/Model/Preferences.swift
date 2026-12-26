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

    func clear(_ id: String) {
        data.removeObject(forKey: "preset/\(id)")
        data.removeObject(forKey: "last/\(id)")
    }
}
