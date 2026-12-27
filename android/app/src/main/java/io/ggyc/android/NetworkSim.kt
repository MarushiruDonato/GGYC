package io.ggyc.android

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import org.json.JSONArray
import org.json.JSONObject

/** 测试用：在本机模拟延迟、丢包和限速。含义见 netsim 库的 NetworkSim。 */
internal data class NetworkSim(
    /** 延迟怎么起伏、丢包怎么成串，取自第几种现成网络。0 是自己选的延迟和丢包。 */
    val kind: Int = 0,
    val delay: Int = 0,
    val loss: Int = 0,
    /** kbps，null 为不限制。 */
    val limit: Int? = null,
    val queues: Boolean = false,
) {
    fun withDelay(ms: Int) = copy(kind = 0, delay = ms)
    fun withLoss(permille: Int) = copy(kind = 0, loss = permille)
    fun withPreset(index: Int, preset: Preset) = copy(kind = index, delay = preset.delay, loss = preset.loss)

    fun toJson() = obj("kind" to kind, "delay" to delay, "loss" to loss, "limit" to limit, "queues" to queues)

    /** 正在模拟什么，不模拟时为“不模拟”。 */
    fun summary(presets: List<Preset>): String {
        val preset = presets.getOrNull(kind)?.takeIf { it.delay == delay && it.loss == loss }
        val link = preset?.label ?: "$delay ms · ${lossLabel(loss)}"
        return join(link.takeUnless { delay == 0 && loss == 0 }, limit) ?: link
    }

    data class Preset(val label: String, val delay: Int, val loss: Int)

    /** 有哪些选项由原生端给出，和电脑端是同一份。 */
    class Options(json: JSONObject) {
        val presets = json.getJSONArray("presets").objects().map { Preset(it.getString("label"), it.getInt("delay"), it.getInt("loss")) }
        val delays = json.getJSONArray("delays").ints()
        val losses = json.getJSONArray("losses").ints()
        val limits = json.getJSONArray("limits").ints()

        private fun JSONArray.ints() = List(length()) { if (isNull(it)) null else getInt(it) }
    }

    companion object {
        val options by lazy { Options(JSONObject(Native.call(obj("op" to "network_sims").toString()))) }

        private fun join(link: String?, limit: Int?) =
            listOfNotNull(link, limit?.let { "限 ${it / 1000} Mbps" }).joinToString(" · ").ifEmpty { null }

        /** 性能角标的数据里写着正在模拟什么，没有模拟时为 null。 */
        fun describe(hud: JSONObject) = join(hud.text("sim").ifEmpty { null }, hud.number("limit")?.toInt())

        /** 千分之几写成百分数：5 → 0.5%，10 → 1%。 */
        fun lossLabel(permille: Int) = if (permille % 10 == 0) "${permille / 10}%" else "${permille / 10}.${permille % 10}%"
    }
}

@Composable
internal fun NetworkSimPanel(sim: NetworkSim, change: (NetworkSim) -> Unit) {
    val options = NetworkSim.options
    var open by remember { mutableStateOf(false) }
    Row(
        Modifier.fillMaxWidth().clip(ButtonShape).clickable { open = !open }.heightIn(min = 48.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Label("模拟网络（测试）", bold = true)
            Label(sim.summary(options.presets), 12, if (sim == NetworkSim(queues = sim.queues)) palette.muted else palette.amber, lines = 2)
        }
        Symbol(if (open) Glyph.Down else Glyph.Next)
    }
    if (!open) return
    Label(
        "在手机上模拟较差的网络，延迟会自然起伏，丢包时好时坏。会话中立即生效，同一条线路上的文件传输可能一起受影响。重启应用后恢复为不模拟。",
        12, palette.muted, lines = 6,
    )
    val preset = options.presets.getOrNull(sim.kind)?.takeIf { it.delay == sim.delay && it.loss == sim.loss }
    Choices("网络类型", options.presets, preset, { it.label }) { change(sim.withPreset(options.presets.indexOf(it), it)) }
    Choices("增加延迟", options.delays, sim.delay, { if (it == 0) "不加" else "$it ms" }) { change(sim.withDelay(it ?: 0)) }
    Choices("丢包率", options.losses, sim.loss, { if (it == 0) "不丢" else NetworkSim.lossLabel(it ?: 0) }) { change(sim.withLoss(it ?: 0)) }
    Choices("限制带宽（Mbps）", options.limits, sim.limit, { it?.let { kbps -> "${kbps / 1000}" } ?: "不限制" }) { change(sim.copy(limit = it)) }
    if (sim.limit != null) Choices("超出带宽时", listOf(false, true), sim.queues, { if (it) "先排队" else "直接丢包" }) { change(sim.copy(queues = it)) }
}

/** 选项长短不一、个数多，一行放不下就换行。 */
@Composable
private fun <T> Choices(name: String, values: List<T>, selected: T?, title: (T) -> String, select: (T) -> Unit) {
    Label(name, 12, palette.sub)
    FlowRow(
        Modifier.fillMaxWidth().selectableGroup(),
        horizontalArrangement = Arrangement.spacedBy(6.dp), verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        values.forEach { value ->
            val active = value == selected
            Box(
                Modifier.clip(ButtonShape).background(if (active) palette.selected else palette.track)
                    .selectable(active, role = Role.RadioButton) { select(value) }
                    .heightIn(min = 38.dp).padding(horizontal = 12.dp),
                contentAlignment = Alignment.Center,
            ) { Label(title(value), 12, if (active) palette.ink else palette.sub, active) }
        }
    }
}
