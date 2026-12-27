package io.ggyc.android

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

class NetworkSimTest {
    /** 与原生端 sim_options 的格式一致。 */
    private val options = NetworkSim.Options(JSONObject("""{"presets":[{"label":"不模拟","delay":0,"loss":0},
        {"label":"良好 Wi-Fi","delay":5,"loss":1}],"delays":[0,20],"losses":[0,5],"limits":[null,50000]}"""))

    @Test fun optionsKeepTheUnlimitedChoice() {
        assertEquals(listOf(null, 50_000), options.limits)
        assertEquals(listOf(0, 20), options.delays)
        assertEquals(NetworkSim.Preset("良好 Wi-Fi", 5, 1), options.presets[1])
    }

    @Test fun fieldNamesMatchTheNativeSide() {
        val json = NetworkSim(3, 60, 10, 5000, true).toJson()
        assertEquals(setOf("kind", "delay", "loss", "limit", "queues"), json.keys().asSequence().toSet())
        assertEquals(listOf(3, 60, 10, 5000, true), listOf("kind", "delay", "loss", "limit", "queues").map(json::get))
        assertTrue("不限速要写成 null，不能省掉", NetworkSim().toJson().run { has("limit") && isNull("limit") })
    }

    @Test fun summaryNamesTheNetworkAndTheLimit() {
        val good = NetworkSim(limit = 50_000).withPreset(1, options.presets[1])
        assertEquals("良好 Wi-Fi · 限 50 Mbps", good.summary(options.presets))
        assertEquals("限 50 Mbps", NetworkSim(limit = 50_000).summary(options.presets))
        assertEquals("不模拟", NetworkSim().summary(options.presets))
        assertEquals("5 ms · 0.5%", good.copy(limit = null).withLoss(5).summary(options.presets))
        assertEquals("20 ms · 0.1%", good.copy(limit = null).withDelay(20).summary(options.presets))
    }

    @Test fun hudDataSaysWhetherAnythingIsSimulated() {
        assertNull(NetworkSim.describe(JSONObject("""{"sim":null,"limit":null}""")))
        assertEquals("限 3 Mbps", NetworkSim.describe(JSONObject("""{"sim":null,"limit":3000}""")))
        assertEquals("手机网络 · 限 3 Mbps", NetworkSim.describe(JSONObject("""{"sim":"手机网络","limit":3000}""")))
    }
}
