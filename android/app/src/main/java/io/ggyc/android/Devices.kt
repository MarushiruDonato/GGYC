package io.ggyc.android

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun DeviceList(vm: MainModel) {
    val online = vm.devices.filter { vm.presence(it.id).reachable }.map { it.id }.toSet()
    // 手指按在列表上时先不重排，松手后再排
    var held by remember { mutableStateOf<Set<String>?>(null) }
    val first = held ?: vm.onlineFirst
    // 在线的在前，两批各按添加顺序（设备记录就是按添加顺序存的）
    val sorted = vm.devices.sortedBy { it.id !in first }
    var pulled by remember { mutableStateOf(false) }
    val list = rememberLazyListState()
    val background = vm.ggyc.session.inBackground
    LaunchedEffect(background) { if (background) list.scrollToItem(0) }
    LaunchedEffect(vm.refreshing) { if (!vm.refreshing) pulled = false }
    BoxWithConstraints(Modifier.fillMaxSize()) {
        val compact = maxWidth < 300.dp
        val margin = if (compact) 10.dp else 16.dp
        Box(Modifier.align(Alignment.BottomEnd).padding(24.dp)) { PixelLogo(58.dp, .11f) }
        PullToRefreshBox(isRefreshing = pulled && vm.refreshing, onRefresh = {
            pulled = true
            vm.refresh()
        }) {
            LazyColumn(
                Modifier.fillMaxSize().pointerInput(Unit) {
                    awaitPointerEventScope {
                        while (true) {
                            val pressed = awaitPointerEvent(PointerEventPass.Initial).changes.any { it.pressed }
                            held = if (pressed) held ?: vm.onlineFirst else null
                        }
                    }
                }, state = list, contentPadding = PaddingValues(margin, 10.dp, margin, 34.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                item {
                    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                        if (!compact) PixelLogo(28.dp)
                        Column(Modifier.weight(1f).padding(start = if (compact) 0.dp else 7.dp)) {
                            Label("GG远程", if (compact) 16 else 19, bold = true)
                            Accent()
                        }
                        Tool(Glyph.Refresh, "刷新设备", onClick = vm::refresh)
                        Action("配对", icon = Glyph.Plus, color = palette.blue, background = palette.blue.copy(.07f), compact = true) {
                            vm.showPair()
                        }
                    }
                }
                if (vm.ggyc.session.state != null) item { ActiveSession(vm) }
                if (sorted.isEmpty()) {
                    item {
                        EmptyHint(Glyph.Monitor, "还没有配对的电脑", "在电脑上打开 GG远程，选择「添加设备」。") {
                            Action("添加第一台设备", icon = Glyph.Plus, primary = true) { vm.showPair() }
                            TextButton(onClick = { vm.tab = Tab.Connect }) { Text("在局域网中查找") }
                        }
                    }
                } else {
                    item {
                        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                            Label("已配对设备 · ${sorted.count { it.id in online }} 台在线", 12, palette.sub, true, modifier = Modifier.weight(1f))
                            if (!compact) Label("下拉刷新", 12, palette.muted)
                        }
                    }
                    items(sorted, key = { it.id }) { device ->
                        DeviceCard(vm, device, compact)
                    }
                }
            }
        }
    }
}

private val StatusTone.dot: Color
    @Composable get() = when (this) {
        StatusTone.GOOD -> palette.green
        StatusTone.ATTENTION -> palette.amber
        StatusTone.MUTED -> palette.muted.copy(.42f)
    }

private val StatusTone.text: Color
    @Composable get() = when (this) {
        StatusTone.GOOD -> palette.successText
        StatusTone.ATTENTION -> palette.warnText
        StatusTone.MUTED -> palette.muted
    }

@Composable
private fun DeviceCard(vm: MainModel, d: Device, compact: Boolean) {
    val presence = vm.presence(d.id)
    val online = presence.reachable
    val active = d.id == vm.selected
    val link = vm.link(d.id)
    val connect = LocalConnect.current
    Row(
        Modifier.fillMaxWidth().clip(CardShape).background(if (active) palette.blue.copy(.08f) else palette.block)
            .clickable {
                vm.selected = d.id
                vm.checkPresence()
            }.padding(start = 12.dp, end = 7.dp, top = 10.dp, bottom = 10.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(9.dp),
    ) {
        if (!compact) MonitorBadge(online, d.controllerOnly)
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                Label(d.name, 15, if (online) palette.ink else palette.sub, true, modifier = Modifier.weight(1f, false))
                Dot(presence.group.tone.dot)
            }
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
                d.platform?.let { Label(it.label, 11, palette.sub) }
                Label(presence.label, 11, presence.group.tone.text, true)
                if (!compact && link != null && presence == DevicePresence.AVAILABLE) {
                    Label("上次 ${link.route}", 11, palette.muted)
                }
            }
        }
        if (!compact && online && link?.rtt != null) {
            Column(horizontalAlignment = Alignment.End, verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Signal(link.rtt)
                Label("上次 ${link.rtt.metric(" ms", 0)}", 10, palette.sub, mono = true)
            }
        }
        if (!d.controllerOnly) {
            Tool(Glyph.Pointer, "远程控制 ${d.name}", background = palette.blue, tint = Color.White) {
                connect(Target(d.name, d.id), false)
            }
        }
    }
}

@Composable
internal fun DeviceDetail(vm: MainModel, d: Device, wide: Boolean) {
    val context = LocalContext.current
    val connect = LocalConnect.current
    val presence = vm.presence(d.id)
    val link = vm.link(d.id)
    var menu by remember { mutableStateOf(false) }
    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp, 10.dp, 16.dp, 28.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            if (!wide) Tool(Glyph.Back, "返回设备列表") { vm.selected = null }
            Spacer(Modifier.weight(1f))
            Tool(Glyph.Edit, "修改设备名") { vm.rename = d }
            Box {
                Tool(Glyph.More, "更多") { menu = true }
                DropdownMenu(expanded = menu, onDismissRequest = { menu = false }) {
                    DropdownMenuItem(
                        text = { Label("取消配对", color = palette.rose) },
                        onClick = { menu = false; vm.unpair = d },
                    )
                }
            }
        }
        Column {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(9.dp)) {
                Label(d.name, 21, bold = true, modifier = Modifier.weight(1f, false), lines = 2)
                Tag(presence.label, presence.group.tone.text)
            }
            Row(
                Modifier.clip(ButtonShape).clickable { context.copyText(d.id) }.height(40.dp),
                verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                d.platform?.let {
                    Symbol(if (it.controllerOnly) Glyph.Phone else Glyph.Monitor, size = 15.dp)
                    Label(it.label, 13, palette.sub)
                }
                Label(d.id.shortId(), 13, palette.muted, mono = true)
                Symbol(Glyph.Copy, size = 15.dp, label = "复制设备 ID")
            }
        }
        presence.pairingNotice?.let { notice ->
            Block(gap = 6.dp, padding = 12.dp) {
                Label(notice, 13, palette.warnText, lines = 4)
                Action("重新配对", icon = Glyph.Plus, compact = true) { vm.showPair() }
            }
        }
        presence.detail?.takeIf { presence.pairingNotice == null && !d.controllerOnly }?.let {
            Label(it, 12, palette.muted, lines = 3)
        }
        if (!wide && vm.ggyc.session.state != null) ActiveSession(vm)
        if (d.controllerOnly) {
            Block(padding = 12.dp) {
                Label("这台设备只能用来控制电脑，不能被连接。", 13, palette.sub, lines = 3)
            }
            return@Column
        }
        val target = Target(d.name, d.id)
        BoxWithConstraints {
            val roomy = maxWidth >= 305.dp
            Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(7.dp)) {
                Action("远程控制", Modifier.weight(1.3f), Glyph.Pointer.takeIf { roomy }, primary = true) { connect(target, false) }
                Action("仅观看", Modifier.weight(1f), Glyph.Eye.takeIf { roomy }) { connect(target, true) }
                Action("测速", Modifier.weight(.9f), Glyph.Activity.takeIf { roomy }) { vm.startTest(d) }
            }
        }
        if (d.files) Action("文件传输", Modifier.fillMaxWidth(), Glyph.Folder) { context.startActivity(vm.ggyc.filesIntent(d)) }
        Row(horizontalArrangement = Arrangement.spacedBy(9.dp)) {
            Block(Modifier.weight(1f), gap = 6.dp, padding = 12.dp) {
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Label("上次线路", 11, palette.muted, modifier = Modifier.weight(1f))
                    Signal(link?.rtt)
                }
                Label(if (link == null) "尚未连接" else "${link.route} · ${link.rtt.metric(" ms")}", 12, bold = true, lines = 2)
            }
            Block(Modifier.weight(1f), gap = 6.dp, padding = 12.dp) {
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Label("连接方式", 11, palette.muted, modifier = Modifier.weight(1f))
                    BridgePixels()
                }
                Label(when {
                    link == null -> "—"
                    link.route == "局域网" -> "直连 · 无需打洞"
                    link.rounds > 0 -> "直连 · 第 ${link.rounds} 轮"
                    else -> link.route
                }, 12, bold = true, lines = 2)
            }
        }
        Label("连接预设", 15, bold = true)
        Block { PresetPanel(vm.preset(d.id), change = { vm.savePreset(d.id, it) }) }
    }
}

@Composable
internal fun PresetPanel(
    preset: Preset,
    codecs: List<Codec> = Codec.entries,
    pickResolution: ((Preset) -> Unit)? = null,
    change: (Preset) -> Unit,
) {
    val p = preset
    Label("分辨率", 12, palette.sub)
    Segments(listOf(0) + Preset.heights, if (p.follow) 0 else p.height, title = { if (it == 0) "跟随" else it.resolution() }) {
        (pickResolution ?: change)(p.copy(height = it.takeIf { h -> h != 0 } ?: p.height, follow = it == 0))
    }
    Toggle("线路太差时自动降低分辨率", p.autoResolution) { change(p.copy(autoResolution = it)) }
    Label("帧率", 12, palette.sub)
    Segments(Preset.rates, p.fps) { change(p.copy(fps = it)) }
    BoxWithConstraints {
        val quality: @Composable () -> Unit = {
            Label("画质", 12, palette.sub)
            Segments(listOf(false, true), p.high, title = { if (it) "高清" else "标准" }) { change(p.copy(high = it)) }
        }
        val codec: @Composable () -> Unit = {
            Label("编码", 12, palette.sub)
            Segments(codecs, p.codec, title = { it.title }) { change(p.copy(codec = it)) }
        }
        if (maxWidth >= 275.dp) {
            Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                Column(Modifier.weight(2f), verticalArrangement = Arrangement.spacedBy(8.dp)) { quality() }
                Column(Modifier.weight(3f), verticalArrangement = Arrangement.spacedBy(8.dp)) { codec() }
            }
        } else Column(verticalArrangement = Arrangement.spacedBy(8.dp)) { quality(); codec() }
    }
    Row(verticalAlignment = Alignment.CenterVertically) {
        Label("延迟模式", 12, palette.sub, modifier = Modifier.weight(1f))
        Label(when (p.latency) {
            Delay.Low -> "收齐即显"
            Delay.Balanced -> "缓冲 20–50 ms"
            Delay.Smooth -> "缓冲 50–150 ms，丢包时最多 450"
        }, 11, palette.muted)
    }
    Segments(Delay.entries, p.latency, title = { it.title }) { change(p.copy(latency = it)) }
    Toggle("远程声音", p.audio) { change(p.copy(audio = it)) }
    Row {
        Label("声音偏移", 12, palette.sub, modifier = Modifier.weight(1f))
        Label("${p.offset} ms", 12, mono = true)
    }
    Row(Modifier.fillMaxWidth().background(palette.track, ButtonShape), horizontalArrangement = Arrangement.spacedBy(2.dp)) {
        listOf(-5, 0, 5).forEach { step ->
            Action(
                when (step) { -5 -> "提前 5ms"; 5 -> "延后 5ms"; else -> "归零" },
                Modifier.weight(1f), compact = true, enabled = step == 0 || p.offset + step in -200..300,
                background = if (step == 0) palette.selected else Color.Transparent,
            ) { change(p.copy(offset = if (step == 0) 0 else (p.offset + step).coerceIn(-200, 300))) }
        }
    }
}
