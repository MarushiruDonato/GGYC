package io.ggyc.android

import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.*
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.boundsInWindow
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay
import kotlin.math.roundToInt

private val bar = Color(0xD618181B)

@Composable
internal fun SessionOverlay(
    vm: SessionController, input: InputRouter, s: SessionState, panel: Panel,
    open: (Panel) -> Unit, rotate: () -> Unit, pip: () -> Unit, files: () -> Unit, portrait: Boolean,
) {
    val active = s.preset.negotiated(s.hud)
    val lower = active.lower()
    val limited = s.hud?.optBoolean("limited") == true
    val monitors = s.hud?.optJSONArray("monitors").objects()
    val controls = s.mode != ControlMode.Watch
    val feedback = rememberKeyFeedback(vm.settings.keyHaptics)
    Box(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing)) {
        if (panel == Panel.None) EdgeHandle(vm.handle) { open(Panel.Toolbar) }
        if (panel != Panel.None) {
            Box(Modifier.fillMaxSize().background(if (panel == Panel.Toolbar) Color.Transparent else Color.Black.copy(.23f))
                .pointerInput(panel) { detectTapGestures { open(Panel.None) } })
        }
        Column(
            Modifier.align(Alignment.TopCenter).padding(9.dp), horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            if (panel == Panel.Toolbar) {
                val mode: @Composable () -> Unit = {
                    Action(s.mode.title, icon = when (s.mode) {
                        ControlMode.Pad -> Glyph.Pad
                        ControlMode.Direct -> Glyph.Tap
                        ControlMode.Watch -> Glyph.Eye
                    }, compact = true) { open(Panel.Mode) }
                }
                val disconnect: @Composable () -> Unit = {
                    Action("断开", color = Color.White, background = Color(0xFFE11D48), compact = true) { open(Panel.Disconnect) }
                }
                val tools: @Composable RowScope.() -> Unit = {
                    if (monitors.size > 1) Tool(Glyph.Screens, "切换显示器", compact = true) { open(Panel.Monitors) }
                    if (controls) {
                        Tool(Glyph.Keyboard, "键盘", compact = true) { feedback(); open(Panel.Keyboard) }
                        Tool(Glyph.Keys, "特殊按键", compact = true) { feedback(); open(Panel.Keys) }
                    }
                    Tool(if (s.preset.audio) Glyph.Sound else Glyph.Mute, "远程声音", compact = true) {
                        vm.change(s.preset.copy(audio = !s.preset.audio))
                    }
                    Tool(Glyph.Sliders, "画质", compact = true) { open(Panel.Quality) }
                    Tool(Glyph.Gauge, "性能角标 · ${s.preset.hud.title}", compact = true) {
                        vm.change(s.preset.copy(hud = s.preset.hud.next()))
                    }
                    if (s.files) Tool(Glyph.Folder, "文件传输", compact = true) { open(Panel.None); files() }
                    Tool(Glyph.Pip, "画中画", compact = true) { open(Panel.None); pip() }
                    Tool(Glyph.Rotate, if (portrait) "切换到横屏" else "切换到竖屏", compact = true) {
                        feedback()
                        open(Panel.None)
                        rotate()
                    }
                }
                Column(Modifier.clip(RoundedCornerShape(22.dp)).background(bar).padding(5.dp)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Spacer(Modifier.width(6.dp))
                        Dot(palette.green)
                        Label(s.target.name, 12, Color.White, true,
                            modifier = if (portrait) Modifier.weight(1f) else Modifier.widthIn(max = 114.dp))
                        mode()
                        if (!portrait) Row(
                            Modifier.weight(1f, fill = false).horizontalScroll(rememberScrollState()),
                            verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(3.dp),
                            content = tools,
                        )
                        disconnect()
                    }
                    if (portrait) Row(
                        Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.SpaceEvenly,
                        content = tools,
                    )
                }
            }
            if (panel in listOf(Panel.None, Panel.Toolbar)) {
                if (s.warning.isNotBlank()) {
                    var show by remember(s.id) { mutableStateOf(true) }
                    if (show || panel == Panel.Toolbar) {
                        Row(Modifier.background(bar, ButtonShape).padding(start = 10.dp), verticalAlignment = Alignment.CenterVertically) {
                            Label(s.warning, 11, palette.amber, modifier = Modifier.weight(1f, false), lines = 2)
                            Tool(Glyph.Close, "收起提示", compact = true) { show = false }
                        }
                    }
                }
                if (limited && vm.showBandwidthHint() && lower != null) {
                    Row(Modifier.background(bar, ButtonShape).padding(start = 10.dp), verticalAlignment = Alignment.CenterVertically) {
                        Label("带宽紧张", 12, palette.amber)
                        Action("降到 ${lower.height.resolution()} ${lower.fps} fps", color = palette.amber, background = Color.Transparent, compact = true) {
                            vm.change(s.preset.applyEdits(active, lower))
                            vm.dismissBandwidthHint()
                        }
                        Tool(Glyph.Close, "忽略降档建议", compact = true) { vm.dismissBandwidthHint() }
                    }
                }
            }
        }
        when (panel) {
            Panel.Quality -> {
                val position = if (portrait) Alignment.BottomCenter else Alignment.CenterEnd
                val dimensions = if (portrait) Modifier.fillMaxWidth().heightIn(max = 590.dp)
                    else Modifier.width(274.dp).fillMaxHeight()
                Column(
                    Modifier.align(position).then(dimensions).background(palette.block.copy(.97f), CardShape)
                        .verticalScroll(rememberScrollState()).padding(14.dp),
                    verticalArrangement = Arrangement.spacedBy(9.dp),
                ) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Label("画质与会话控制", 16, bold = true, modifier = Modifier.weight(1f))
                        Tool(Glyph.Close, "收起画质", compact = true) { open(Panel.None) }
                    }
                    val offered = s.hud?.optJSONArray("codecs").strings()
                    PresetPanel(
                        active, Codec.entries.filter { it.wire != null && (offered.isEmpty() || it.wire in offered) },
                        pickResolution = { vm.change(s.preset.applyEdits(active, it, picked = true), picked = true) },
                    ) { vm.change(s.preset.applyEdits(active, it)) }
                    Label("画面缩放", 12, palette.sub)
                    Segments(ScaleMode.entries, input.view.mode, title = { it.title }) {
                        input.view = input.view.resetZoom(it)
                    }
                    Label("性能角标", 12, palette.sub)
                    Segments(HudStyle.entries, s.preset.hud, title = { it.title }) { vm.change(s.preset.copy(hud = it)) }
                    NetworkSimPanel(vm.networkSim, vm::simulate)
                    if (controls) Action("释放全部按键", Modifier.fillMaxWidth(), Glyph.Release, background = palette.track) {
                        feedback()
                        input.release()
                    }
                }
            }
            Panel.Mode -> Block(Modifier.align(Alignment.TopCenter).padding(16.dp).widthIn(max = 400.dp)) {
                Label("操控模式", bold = true)
                Segments(ControlMode.entries, s.mode, title = { it.title }) {
                    vm.mode(it)
                    open(Panel.None)
                }
                Label(
                    if (s.mode == ControlMode.Direct) "像平板一样操作：轻点单击，单指滑动滚动页面，长按松手为右键，长按后拖动可拖拽或选中文字。双指捏合缩放，放大后双指滑动平移。"
                    else "单指连点两下打开，第二下按住移动可拖拽，松手放下。双指轻点为右键，双指上下或左右滑动可滚动。",
                    12, palette.sub, lines = 4,
                )
            }
            Panel.Monitors -> Block(Modifier.align(Alignment.TopCenter).padding(16.dp).widthIn(max = 440.dp)) {
                Label("选择显示器", bold = true)
                Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                    monitors.forEach { m ->
                        val index = m.getInt("index")
                        val active = s.hud?.optInt("monitor")?.let { if (it == -1) m.optBoolean("is_primary") else it == index } == true
                        val color = if (active) Violet else palette.muted
                        Column(
                            Modifier.clickable { vm.monitor(index); open(Panel.None) }.padding(7.dp),
                            horizontalAlignment = Alignment.CenterHorizontally,
                        ) {
                            Box(Modifier.size(48.dp, 32.dp).border(2.dp, color), contentAlignment = Alignment.Center) {
                                Box(Modifier.align(Alignment.TopStart).padding(4.dp)) { Dot(if (active) Cyan else color, 4.dp) }
                                Label((index + 1).toString(), 14, bold = true)
                            }
                            Box(Modifier.size(6.dp, 4.dp).background(color))
                            Box(Modifier.size(20.dp, 3.dp).background(color))
                            Label("${m.optInt("width")}×${m.optInt("height")}", 11, palette.sub, mono = true)
                        }
                    }
                }
            }
            Panel.Disconnect -> Block(Modifier.align(Alignment.Center).padding(18.dp).widthIn(max = 330.dp), padding = 18.dp) {
                Label("断开远程会话？", 17, bold = true)
                Label(s.target.name, 14, palette.sub)
                Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                    Action("取消", Modifier.weight(1f), background = palette.track) { open(Panel.None) }
                    Action("断开", Modifier.weight(1f), color = Color.White, background = Color(0xFFE11D48), onClick = vm::disconnect)
                }
            }
            else -> Unit
        }
    }
}

internal class HandlePosition(initial: Dock) {
    var dock by mutableStateOf(initial)
    var fraction by mutableFloatStateOf(.46f)
    var bounds: Rect? = null
}

@Composable
private fun EdgeHandle(handle: HandlePosition, show: () -> Unit) {
    DisposableEffect(handle) { onDispose { handle.bounds = null } }
    val dock = handle.dock
    val fraction = handle.fraction
    var touch by remember { mutableIntStateOf(0) }
    var dim by remember { mutableStateOf(false) }
    LaunchedEffect(touch) { dim = false; delay(3000); dim = true }
    val alpha by animateFloatAsState(if (dim) .35f else 1f, label = "handle")
    BoxWithConstraints(Modifier.fillMaxSize()) {
        val density = LocalDensity.current
        val edge = with(density) { 48.dp.toPx() }
        val w = (constraints.maxWidth - edge).coerceAtLeast(1f)
        val h = (constraints.maxHeight - edge).coerceAtLeast(1f)
        val start = when (dock) {
            Dock.Top -> Offset(w * fraction, 0f)
            Dock.Left -> Offset(0f, h * fraction)
            Dock.Right -> Offset(w, h * fraction)
        }
        val position by rememberUpdatedState(start)
        val align = when (dock) { Dock.Top -> Alignment.TopCenter; Dock.Left -> Alignment.CenterStart; Dock.Right -> Alignment.CenterEnd }
        Box(
            Modifier.offset { IntOffset(start.x.roundToInt(), start.y.roundToInt()) }.size(48.dp)
                .onGloballyPositioned { handle.bounds = it.boundsInWindow() }
                .systemGestureExclusion()
                .semantics {
                    contentDescription = "会话工具栏"
                    onClick { show(); true }
                }
                .pointerInput(w, h) {
                    var next = position
                    detectDragGestures(onDragStart = { next = position }) { change, delta ->
                        change.consume()
                        touch++
                        next = Offset((next.x + delta.x).coerceIn(0f, w), (next.y + delta.y).coerceIn(0f, h))
                        handle.dock = when {
                            next.y < minOf(next.x, w - next.x) -> Dock.Top
                            next.x < w / 2 -> Dock.Left
                            else -> Dock.Right
                        }
                        handle.fraction = if (handle.dock == Dock.Top) next.x / w else next.y / h
                    }
                }
                .pointerInput(Unit) { detectTapGestures { touch++; show() } },
            contentAlignment = align,
        ) {
            val top = dock == Dock.Top
            Box(
                Modifier.alpha(alpha).size(if (top) 46.dp else 17.dp, if (top) 17.dp else 46.dp)
                    .background(bar, RoundedCornerShape(10.dp)).border(1.dp, Color.White.copy(.17f), RoundedCornerShape(10.dp)),
                contentAlignment = Alignment.Center,
            ) { Indicator(!top) }
        }
    }
}
