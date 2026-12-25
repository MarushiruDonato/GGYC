package io.ggyc.android

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import org.json.JSONArray
import org.json.JSONObject

@Composable
internal fun Diagnostics(vm: MainModel) {
    val context = LocalContext.current
    val report = vm.report
    var reveal by remember(report) { mutableStateOf(false) }
    fun address(text: String) = if (reveal) text else text.maskAddress()
    Column(Modifier.fillMaxSize().padding(horizontal = 16.dp)) {
        Column(
            Modifier.weight(1f).fillMaxWidth().verticalScroll(rememberScrollState()).padding(vertical = 10.dp),
            verticalArrangement = Arrangement.spacedBy(13.dp),
        ) {
            Heading("网络诊断") {
                Action(if (vm.diagnosing) "检测中…" else "重新检测", primary = true, compact = true, enabled = !vm.diagnosing) { vm.diagnose(true) }
            }
            when {
                vm.doctorError.isNotBlank() -> Note(vm.doctorError, palette.rose)
                report == null -> {
                    LinearProgressIndicator(Modifier.fillMaxWidth())
                    EmptyHint(Glyph.Activity, "正在分析当前网络", "检测信令、NAT 类型和公网地址…")
                }
                else -> {
                    val signal = report.optBoolean("signaling")
                    val fixed = report.text("nat") == "映射固定"
                    val tone = if (!signal) palette.rose else if (fixed) palette.successText else palette.warnText
                    Box(Modifier.fillMaxWidth().background(tone.copy(.08f), CardShape).padding(12.dp)) {
                        Corner(Modifier.align(Alignment.TopEnd))
                        Row(
                            Modifier.padding(3.dp), verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(11.dp),
                        ) {
                            Symbol(if (signal && fixed) Glyph.Check else Glyph.Alert, tone, 24.dp)
                            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                Label(report.text("verdict"), 17, tone, bold = true)
                                Label(report.text("detail"), 12, palette.sub, lines = 6)
                            }
                        }
                    }
                    Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                        MetricTile("信令服务", if (signal) "已连接" else "未连接", Glyph.Server, Modifier.weight(1f),
                            tint = if (signal) palette.successText else palette.rose)
                        MetricTile("NAT 类型", report.text("nat"), Glyph.Share, Modifier.weight(1f),
                            footer = report.optJSONArray("ports")?.takeIf { it.length() > 0 }?.let { "端口 $it" }.orEmpty())
                    }
                    Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                        val lan = report.optJSONArray("lan").strings().joinToString(transform = ::address)
                        MetricTile("IPv4 · ${vm.ggyc.networkLabel()}", address(report.text("ip", "未测出")), Glyph.Globe,
                            Modifier.weight(1f), if (lan.isNotEmpty()) "局域网 $lan" else "", mono = true)
                        MetricTile("公网 IPv6", address(report.text("ipv6", "不可用")), Glyph.Link, Modifier.weight(1f),
                            tint = if (!report.isNull("ipv6")) palette.violet else palette.muted, mono = true)
                    }
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Action(if (reveal) "隐藏地址" else "显示地址", Modifier.weight(1f), Glyph.Eye, compact = true) {
                            reveal = !reveal
                        }
                        Action("复制完整诊断", Modifier.weight(1.3f), Glyph.Copy, compact = true) {
                            context.copyText(report.text("text"), sensitive = true)
                        }
                    }
                    Note("到某台电脑的实际延迟、丢包和上下行带宽，请在已配对设备的详情页点「测速」。")
                }
            }
        }
        HorizontalDivider(color = palette.line)
        Row(verticalAlignment = Alignment.CenterVertically) {
            Label("本机设备 ID", 13, palette.muted, modifier = Modifier.weight(1f))
            Label(vm.selfId.shortId(), 12, mono = true)
            Tool(Glyph.Copy, "复制本机 ID") { context.copyText(vm.selfId) }
        }
    }
}

@Composable
private fun MetricTile(
    title: String, value: String, icon: Glyph, modifier: Modifier,
    footer: String = "", tint: Color = palette.ink, mono: Boolean = false,
) {
    Block(modifier.heightIn(min = 132.dp), gap = 6.dp, padding = 12.dp) {
        Symbol(icon, size = 17.dp)
        Label(title, 12, palette.muted)
        Label(value, 14, tint, bold = true, mono = mono, lines = 4)
        if (footer.isNotEmpty()) Label(footer, 11, palette.sub, mono = true, lines = 4)
    }
}

@Composable
internal fun Steps(titles: List<String>, step: Int, finished: Boolean = false) {
    Column(verticalArrangement = Arrangement.spacedBy(7.dp)) {
        val line = palette.track
        val done = palette.green
        val active = palette.blue
        Canvas(Modifier.fillMaxWidth().height(14.dp)) {
            val w = size.width / titles.size
            val half = size.height / 2
            val side = 12.dp.toPx()
            drawLine(line, Offset(w / 2, half), Offset(size.width - w / 2, half), 2.dp.toPx())
            drawLine(active, Offset(w / 2, half), Offset(w * (step + .5f), half), 2.dp.toPx())
            titles.indices.forEach { i ->
                val color = when { i < step || finished -> done; i == step -> active; else -> Color(0xFFCBD5E1) }
                drawRect(color, Offset(w * (i + .5f) - side / 2, half - side / 2), Size(side, side))
            }
        }
        Row {
            titles.forEachIndexed { i, title ->
                val color = when { i < step || finished -> palette.successText; i == step -> active; else -> palette.muted }
                Box(Modifier.weight(1f), contentAlignment = Alignment.Center) { Label(title, 11, color, true) }
            }
        }
    }
}

@Composable
internal fun NetworkTest(vm: MainModel, state: ProbeState) {
    fun close() { if (state.running) vm.stopTest() else vm.dismissTest() }
    Dialog(
        onDismissRequest = ::close,
        properties = DialogProperties(usePlatformDefaultWidth = false, dismissOnClickOutside = false),
    ) {
        Box(Modifier.fillMaxSize().background(palette.canvas), contentAlignment = Alignment.TopCenter) {
            Column(
                Modifier.widthIn(max = 680.dp).fillMaxSize().systemBarsPadding()
                    .verticalScroll(rememberScrollState()).padding(16.dp),
                verticalArrangement = Arrangement.spacedBy(15.dp),
            ) {
                Heading("网络测试") { Action(if (state.running) "取消测试" else "关闭", compact = true, onClick = ::close) }
                Label(state.device.name, 16, bold = true)
                Steps(listOf("建立直连", "空载延迟", "下行带宽", "上行带宽"), state.step, !state.running && !state.interrupted)
                Note(state.text, if (state.interrupted) palette.warnText else palette.sub)
                val result = state.results
                result?.optJSONArray("bars")?.let { Curve(it) }
                val latency = result?.optJSONObject("latency")
                Block {
                    Label("空载往返延迟", 14, bold = true)
                    if (latency == null) Label("未测出", 13, palette.muted) else {
                        PairLine("平均 / 最低 / 最高", listOf("avg","min","max").joinToString(" / ") { latency.number(it).metric() } + " ms")
                        PairLine("抖动", latency.number("jitter").metric(" ms"))
                        PairLine("丢包", latency.number("loss").metric("%", 2))
                    }
                }
                Bandwidth("下行 · 电脑到手机", result?.optJSONObject("down"), result?.text("suggestion"))
                Bandwidth("上行 · 手机到电脑", result?.optJSONObject("up"), null)
                state.route?.let { r ->
                    Block {
                        Label("线路与 NAT", bold = true)
                        PairLine(r.text("route"), r.text("addr"))
                        if (r.optBoolean("direct")) {
                            PairLine("打洞", "局域网直连，没有打洞")
                        } else {
                            PairLine("打洞轮次", r.optInt("rounds").toString())
                            PairLine("探测 / 信令 / 直连", listOf("stun","signal","connect").joinToString(" / ") { r.text(it, "—") } + " ms")
                            PairLine("本机", r.text("local", "未测出"))
                            PairLine("对方", r.text("remote", "未测出"))
                            PairLine("本机 IPv6", r.text("local6", "—"))
                            PairLine("对方 IPv6", r.text("remote6", "—"))
                        }
                    }
                }
                Label("结果仅供参考，关闭即清除，不会修改连接预设。", 12, palette.muted, lines = 2)
            }
        }
    }
}

@Composable
private fun Bandwidth(title: String, stats: JSONObject?, suggestion: String?) {
    Block {
        Label(title, 14, bold = true)
        if (stats == null) Label("未测出", color = palette.muted) else {
            PairLine("稳定可用", (if (stats.optBoolean("ceiling")) "≥ " else "") + stats.text("stable", "未测出"))
            PairLine("峰值", stats.text("peak", "未测出"))
            PairLine("满载延迟上涨", stats.number("rise").metric(" ms"))
            PairLine("满载丢包", stats.number("loss").metric("%", 2))
            if (!suggestion.isNullOrEmpty()) Label(suggestion, 13, palette.successText, true, lines = 2)
        }
    }
}

@Composable
private fun PairLine(left: String, right: String) {
    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Label(left, 12, palette.sub)
        Spacer(Modifier.weight(1f))
        Label(right, 12, mono = true, lines = 5)
    }
}

@Composable
private fun Curve(data: JSONArray) {
    val colors = listOf(Color(0xFF94A3B8), palette.blue, palette.violet, palette.rose)
    val samples = List(data.length()) { data.optJSONArray(it) }
    val max = samples.maxOfOrNull { it?.optDouble(1) ?: 0.0 }?.coerceAtLeast(1.0) ?: 1.0
    Block {
        Label("往返延迟 · 峰值 ${max.metric(" ms")}", 14, bold = true)
        Row(horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
            listOf("空载", "下行", "上行", "丢包").forEachIndexed { i, text ->
                Dot(colors[i])
                Label(text, 11, palette.sub)
            }
        }
        Canvas(Modifier.fillMaxWidth().height(78.dp)) {
            val w = size.width / samples.size.coerceAtLeast(1)
            samples.forEachIndexed { i, sample ->
                if (sample == null) return@forEachIndexed
                val rtt = sample.getDouble(1)
                val color = if (rtt < 0) colors.last() else colors[sample.getInt(0) - 1]
                val h = if (rtt < 0) size.height else (rtt / max).toFloat() * size.height
                val bar = h.coerceAtLeast(2f)
                drawRect(color, Offset(w * i, size.height - bar), Size(w * .76f, bar))
            }
        }
    }
}
