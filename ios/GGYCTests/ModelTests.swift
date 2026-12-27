import Foundation
import Testing

@MainActor struct ModelTests {
    @Test func shortCodesAreNormalizedAsAWhole() {
        #expect(normalizeCode(" abcd-efgh ") == "ABCDEFGH")
        #expect(normalizeCode("ILO0-１２３４") == "11001234")
        #expect(normalizeCode("ABCDEFGHJ") == nil)
        #expect(normalizeCode("ABCU") == nil)
    }

    @Test func presetSurvivesARoundTripAndRejectsUnknownValues() {
        var preset = Preset()
        preset.height = 1440
        preset.fps = 120
        preset.codec = .hevc
        preset.offset = -35
        preset.high = true
        #expect(Preset(JSON(text: JSON.encode(preset.json))) == preset)
        let odd = Preset(JSON(text: #"{"height":999,"fps":7,"codec":"av1","offset":9999}"#))
        #expect(odd.height == 1080 && odd.fps == 60 && odd.codec == .auto && odd.offset == 300)
    }

    /// 画面临时降档时，只记下用户真的改过的项。
    @Test func editsKeepTheWantedValuesTheUserDidNotTouch() {
        var wanted = Preset()
        wanted.height = 2160
        let hud = JSON(text: #"{"profile":{"height":720,"fps":60,"codec":"hevc","quality":"standard"}}"#)
        let shown = wanted.negotiated(hud)
        #expect(shown.height == 720 && shown.codec == .hevc)
        var edited = shown
        edited.fps = 30
        let next = wanted.applying(shown: shown, edited: edited)
        #expect(next.height == 2160 && next.fps == 30 && next.codec == .auto)
        #expect(wanted.applying(shown: shown, edited: shown, picked: true).height == 720)
    }

    /// 与原生端 sim_options 的格式一致。
    private let sims = NetworkSim.Options(JSON(text: #"""
    {"presets":[{"label":"不模拟","delay":0,"loss":0},{"label":"良好 Wi-Fi","delay":5,"loss":1}],
     "delays":[0,20],"losses":[0,5],"limits":[null,50000]}
    """#))

    @Test func simulatedNetworkOptionsKeepTheUnlimitedChoice() {
        #expect(sims.limits == [nil, 50_000])
        #expect(sims.delays == [0, 20])
        #expect(sims.presets[1] == NetworkSim.Preset(label: "良好 Wi-Fi", delay: 5, loss: 1))
    }

    @Test func theNativeSideOffersTheOptions() async throws {
        let folder = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        _ = try await Bridge.open(identity: folder, logs: folder)
        let options = NetworkSim.Options(try await Bridge.request(["op": "network_sims"]))
        #expect(options.presets.first == NetworkSim.Preset(label: "不模拟", delay: 0, loss: 0))
        #expect(options.presets.count > 2 && options.limits.contains(nil) && options.limits.count > 1)
        #expect(options.delays.first == 0 && options.losses.first == 0)
    }

    @Test func simulatedNetworkFieldsMatchTheNativeSide() {
        let json = NetworkSim(kind: 3, delay: 60, loss: 10, limit: 5000, queues: true).json
        #expect(Set(json.keys) == ["kind", "delay", "loss", "limit", "queues"])
        #expect(NetworkSim().json["limit"] is NSNull, "不限速要写成 null，不能省掉")
    }

    @Test func simulatedNetworkSummaryNamesTheNetworkAndTheLimit() {
        var good = NetworkSim(limit: 50_000)
        #expect(good.summary(sims.presets) == "限 50 Mbps")
        good.use(1, of: sims.presets)
        #expect(good.summary(sims.presets) == "良好 Wi-Fi · 限 50 Mbps")
        #expect(NetworkSim().summary(sims.presets) == "不模拟")
        #expect(NetworkSim(kind: 0, delay: 5, loss: 5).summary(sims.presets) == "5 ms · 0.5%")
        #expect(NetworkSim(kind: 0, delay: 20, loss: 10).summary(sims.presets) == "20 ms · 1%")
    }

    @Test func hudDataSaysWhetherAnythingIsSimulated() {
        #expect(NetworkSim.describe(JSON(text: #"{"sim":null,"limit":null}"#)) == nil)
        #expect(NetworkSim.describe(JSON(text: #"{"sim":null,"limit":3000}"#)) == "限 3 Mbps")
        #expect(NetworkSim.describe(JSON(text: #"{"sim":"手机网络","limit":3000}"#)) == "手机网络 · 限 3 Mbps")
    }

    @Test func retriesOnlyAfterAVerifiedSessionShowedAPicture() {
        var state = SessionState(target: Target(name: "a", kind: .device("x")), preset: Preset(), mode: .pad)
        #expect(state.nextRetry(verified: true, streamed: false) == nil)
        #expect(state.nextRetry(verified: false, streamed: true) == nil)
        #expect(state.nextRetry(verified: true, streamed: true) == 1)
        state.retry = 3
        #expect(state.nextRetry(verified: true, streamed: true) == nil)
    }
}
