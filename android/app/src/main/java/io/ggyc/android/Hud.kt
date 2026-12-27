package io.ggyc.android

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.detectDragGesturesAfterLongPress
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.unit.dp
import org.json.JSONObject

@Composable
internal fun Hud(s: SessionState, controller: SessionController, settings: () -> Unit) {
    val data = s.hud ?: return
    val right = controller.hudRight
    val bottom = controller.hudBottom
    val style = s.preset.hud
    val ink = if ((data.number("finalLoss") ?: 0.0) > 0) palette.amber else Color.White
    val rtt = data.number("rtt").metric(" ms")
    val loss = data.number("finalLoss").metric("%", 2)
    val profile = data.optJSONObject("profile")
    // 正在模拟网络时要标明，免得把模拟的延迟、丢包当成真的
    val simulated = NetworkSim.describe(data)
    val mark = if (simulated == null) "" else "（模拟）"
    val label = if (profile == null) s.preset.label else
        "${profile.optInt("height").resolution()} ${profile.optInt("fps")} fps ${profile.text("codec").uppercase()}"
    BoxWithConstraints(Modifier.fillMaxSize().safeDrawingPadding().padding(10.dp)) {
        val w = constraints.maxWidth
        val h = constraints.maxHeight
        val current by rememberUpdatedState(s)
        val align = when {
            right && bottom -> Alignment.BottomEnd
            right -> Alignment.TopEnd
            bottom -> Alignment.BottomStart
            else -> Alignment.TopStart
        }
        Column(
            Modifier.align(align).widthIn(max = 300.dp).background(Color.Black.copy(.78f), RoundedCornerShape(8.dp))
                .pointerInput(style) {
                    detectTapGestures(
                        onTap = {
                            controller.change(current.preset.copy(hud = style.next()))
                        },
                        onDoubleTap = { settings() },
                    )
                }
                .pointerInput(w, h) {
                    var point = Offset.Zero
                    detectDragGesturesAfterLongPress(
                        onDragStart = {
                            point = it + Offset(
                                if (controller.hudRight) (w - size.width).toFloat() else 0f,
                                if (controller.hudBottom) (h - size.height).toFloat() else 0f,
                            )
                        },
                        onDragEnd = {
                            controller.hudRight = point.x > w / 2
                            controller.hudBottom = point.y > h / 2
                        },
                    ) { event, delta -> event.consume(); point += delta }
                }
                .padding(horizontal = 10.dp, vertical = 7.dp),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            if (style == HudStyle.Compact) {
                Label((if (simulated == null) "" else "模拟 · ") + "$label · $rtt · $loss", 10, ink, mono = true)
            } else {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    Dot(palette.green, 5.dp)
                    Label("${s.route} · $label", 11, Color.White, true)
                }
                HudLine("时长", data.optLong("time").durationText())
                HudLine("采集至解码", data.number("endToEnd").metric(" ms"))
                simulated?.let { HudLine("模拟网络", it, palette.amber) }
                HudLine("RTT$mark", rtt)
                HudLine("采 / 编 / 解", listOf("capture", "encode", "decode").joinToString(" / ") { data.number(it).metric() } + " ms")
                HudLine("接收 / 帧率", data.number("rx").metric(" Mbps") + " / " + data.number("fps").metric(" fps", 0))
                HudLine("丢包 / 补发后$mark", data.number("loss").metric("%", 2) + " / $loss", ink)
                RttHistory(data)
            }
        }
    }
}

@Composable
private fun HudLine(name: String, value: String, color: Color = Color.White) {
    Row(Modifier.width(203.dp), horizontalArrangement = Arrangement.SpaceBetween) {
        Label(name, 10, Color(0xFFD1D5DB))
        Label(value, 10, color, mono = true)
    }
}

@Composable
private fun RttHistory(data: JSONObject) {
    val history = data.optJSONArray("history") ?: return
    val points = List(history.length()) { history.getJSONArray(it) }
    val peak = points.maxOfOrNull { it.optDouble(1, 0.0) }?.coerceAtLeast(5.0) ?: 5.0
    Canvas(Modifier.width(203.dp).height(29.dp)) {
        var previous: Offset? = null
        for (sample in points) {
            val x = (1f - sample.optDouble(0).toFloat() / 30f) * size.width
            if (sample.isNull(1)) {
                previous = null
                drawLine(Color(0xFFFB7185), Offset(x, 0f), Offset(x, size.height), 2f)
                continue
            }
            val next = Offset(x, size.height * (1f - (sample.optDouble(1) / peak).toFloat()))
            previous?.let { drawLine(Color(0xFF93C5FD), it, next, 1.4.dp.toPx()) }
            previous = next
        }
    }
}
