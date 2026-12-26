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

    @Test func retriesOnlyAfterAVerifiedSessionShowedAPicture() {
        var state = SessionState(target: Target(name: "a", kind: .device("x")), preset: Preset(), mode: .pad)
        #expect(state.nextRetry(verified: true, streamed: false) == nil)
        #expect(state.nextRetry(verified: false, streamed: true) == nil)
        #expect(state.nextRetry(verified: true, streamed: true) == 1)
        state.retry = 3
        #expect(state.nextRetry(verified: true, streamed: true) == nil)
    }
}
