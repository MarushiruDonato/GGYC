package io.ggyc.android

import androidx.compose.ui.text.AnnotatedString
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

class ModelsTest {
    @Test fun codeMatchesShortCodeAlphabetAndAliases() {
        assertEquals("0111VXY2", normalizeCode(" ＯｉＬ1－vXy２ "))
        assertEquals("13Z4ABCD", normalizeCode("1_3z-4— aＢＣＤ"))
        assertEquals("A", normalizeCode(" a"))
        assertEquals("ABC1-DE23", "ABC1DE23".groupedCode())
        for (bad in listOf("ABCD-EF123", "ABCD:1234", "ABC-U", "abcd！", "☀", "ß2345678")) {
            assertNull(bad, normalizeCode(bad))
        }
    }

    @Test fun separatorNeverConsumesAnOriginalCursorPosition() {
        for (n in 0..8) {
            val raw = "12345678".take(n)
            val transformed = GroupCode.filter(AnnotatedString(raw))
            assertEquals(raw.groupedCode(), transformed.text.text)
            val map = transformed.offsetMapping
            for (i in 0..n) assertEquals(i, map.transformedToOriginal(map.originalToTransformed(i)))
            for (i in 0..transformed.text.length) assertTrue(map.transformedToOriginal(i) in 0..n)
            if (n > 4) assertEquals(4, map.transformedToOriginal(5))
        }
    }

    @Test fun presetJsonAndCorruptedPreferences() {
        val p = Preset(2160, 144, true, true, Codec.Hevc, Delay.Smooth, false, -135, HudStyle.Detail)
        assertEquals(p, Preset.parse(JSONObject(p.toJson().toString())))
        assertEquals(Preset(), Preset.parse(JSONObject()))
        assertEquals(Preset(), Preset.parse(Preset().toJson()))
        assertEquals(Preset(offset = -200), Preset.parse(
            obj("height" to 1, "fps" to 55, "offset" to -600, "latency" to "?", "codec" to "av1", "hud" to "bad")
        ))
        assertEquals(300, Preset.parse(obj("offset" to 400)).offset)
        assertEquals(5, Preset.parse(obj("offset" to 7)).offset)
        assertTrue(Preset().toJson().isNull("codec"))
    }

    @Test fun negotiationAndOneOffChoicesDoNotOverwriteOtherPreferences() {
        val requested = Preset(fps = 144, follow = true)
        val hud = obj("profile" to obj("height" to 1440, "fps" to 90, "codec" to "hevc"), "follow" to true)
        val shown = requested.negotiated(hud)
        assertEquals(Preset(height = 1440, fps = 90, follow = true, codec = Codec.Hevc), shown)
        val edit = requested.applyEdits(shown, shown.copy(high = true, offset = 35))
        assertEquals(requested.copy(high = true, offset = 35), edit)
        val session = edit.copy(codec = Codec.Avc, latency = Delay.Balanced, audio = false, hud = HudStyle.Detail)
        assertEquals(edit.copy(hud = HudStyle.Detail), session.persistSessionChanges(requested))
        assertEquals(1440, requested.applyEdits(shown, shown.copy(follow = false)).height)
    }

    @Test fun reconnectingUsesTheQualityChosenDuringTheLastSession() {
        val stored = mutableMapOf("id" to Preset(height = 1080))
        val presets = DevicePresets(stored::get, stored::set)
        assertEquals(1080, presets["id"]?.height)
        // 会话里改画质直接写存储，不经过界面
        stored["id"] = Preset(height = 1440)
        assertEquals(1440, presets["id"]?.height)
        presets.save("id", Preset(height = 720))
        assertEquals(Preset(height = 720), stored["id"])
        assertEquals(720, presets["id"]?.height)
    }

    @Test fun lastLinkSavedByAnOlderVersionStillReads() {
        val old = JSONObject("""{"route":"局域网","rtt":2.5,"rounds":0,"height":1080,"fps":60}""")
        assertEquals(LastLink("局域网", 2.5, 0), LastLink.parse(old))
        assertEquals(LastLink("直连", null, 3), LastLink.parse(LastLink("直连", null, 3).toJson()))
    }

    @Test fun automaticResolutionIsOnUnlessTurnedOff() {
        assertTrue(Preset.parse(obj("height" to 1080)).autoResolution)
        val off = Preset(height = 2160, autoResolution = false)
        assertEquals(off, Preset.parse(off.toJson()))
        // 临时降档时关掉：只改这一项，记着的分辨率不变
        val requested = Preset(height = 2160)
        val shown = requested.negotiated(obj("profile" to obj("height" to 1440)))
        assertEquals(off, requested.applyEdits(shown, shown.copy(autoResolution = false)))
    }

    @Test fun pickingTheTemporarilyLoweredResolutionIsRemembered() {
        val requested = Preset(height = 2160)
        val shown = requested.negotiated(obj("profile" to obj("height" to 1440)))
        assertEquals(1440, requested.applyEdits(shown, shown, picked = true).height)
        assertEquals(2160, requested.applyEdits(shown, shown.copy(height = 2160), picked = true).height)
        // 改别的项不算选了分辨率
        assertEquals(Preset(height = 2160, fps = 90), requested.applyEdits(shown, shown.copy(fps = 90)))
        // 点“跟随”不改记着的固定高度
        assertEquals(Preset(height = 2160, follow = true), requested.applyEdits(shown, shown.copy(follow = true), picked = true))
    }

    @Test fun lowerBandwidthDropsResolutionBeforeFramesAndStopsFollowing() {
        var p = Preset(2160, 90, follow = true, high = true)
        for (target in listOf(1440, 1080, 720)) {
            p = requireNotNull(p.lower())
            assertEquals(target, p.height)
            assertFalse(p.follow)
            assertTrue(p.high)
            assertEquals(90, p.fps)
        }
        p = requireNotNull(p.lower())
        assertEquals(30, p.fps)
        assertNull(p.lower())
    }

    @Test fun connectionTypesKeepPairingAndTemporaryCodesSeparate() {
        val temp = Target("临时连接", code = "1234ABCD")
        assertEquals("temp", temp.toJson().getString("kind"))
        assertFalse(temp.toString().contains("1234ABCD"))
        val manual = Target("电脑", addr = "192.0.2.20")
        assertTrue(manual.manual)
        assertTrue(manual.toJson().isNull("expected"))
        val discovered = manual.copy(device = "test-id")
        assertFalse(discovered.manual)
        assertEquals("test-id", discovered.toJson().getString("expected"))
        assertEquals("device", Target("电脑", "test-id").toJson().getString("kind"))
    }

    @Test fun onlyPhonesAreControllerOnlyAndUnknownSystemsStayConnectable() {
        assertEquals(Platform.WINDOWS, Platform.fromWire("windows"))
        assertEquals("Mac", Platform.fromWire("macos")?.label)
        assertNull(Platform.fromWire(""))
        assertNull(Platform.fromWire("future-os"))
        assertTrue(Device("id", "手机", Platform.fromWire("android")).controllerOnly)
        for (system in listOf("windows", "macos", "linux", "", "future-os")) {
            assertFalse(system, Device("id", "电脑", Platform.fromWire(system)).controllerOnly)
        }
    }

    @Test fun maskAddressHidesSensitiveSegments() {
        assertEquals("203.0.••.12", "203.0.113.12".maskAddress())
        assertEquals("2001:…:9", "2001:db8:3::9".maskAddress())
        assertEquals("未测出", "未测出".maskAddress())
    }

    @Test fun hudCyclesAndMetricsUseStableUnits() {
        assertEquals(HudStyle.Detail, HudStyle.Detail.next().next().next())
        assertEquals("0:05", 5L.durationText())
        assertEquals("1:01:01", 3661L.durationText())
        assertEquals("—", obj("rtt" to null).number("rtt").metric(" ms"))
        assertEquals("2.5 ms", 2.5.metric(" ms"))
    }
}
