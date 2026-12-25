package io.ggyc.android

import android.graphics.Matrix
import android.graphics.Rect
import android.graphics.RectF
import android.graphics.SurfaceTexture
import android.view.Surface
import android.view.TextureView
import androidx.activity.compose.BackHandler
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.waitForUpOrCancellation
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.boundsInWindow
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import kotlinx.coroutines.delay
import kotlin.math.roundToInt

internal enum class Panel { None, Toolbar, Keys, Keyboard, Quality, Mode, Disconnect, Monitors }

@Composable
internal fun SessionScreen(
    controller: SessionController, state: SessionState, input: InputRouter,
    pip: Boolean, showPip: () -> Unit, rotate: () -> Unit, diagnose: () -> Unit, openFiles: () -> Unit,
    videoBounds: (Rect) -> Unit,
) {
    var panel by remember(state.id) { mutableStateOf(Panel.None) }
    val keyboard = panel == Panel.Keyboard || panel == Panel.Keys
    fun open(next: Panel) {
        if (next != panel) {
            input.release()
            panel = next
        }
    }
    LaunchedEffect(state.phase, pip) {
        // 同一会话短暂重建画面时保持输入框挂载。新会话、画中画和结束会话仍收起键盘。
        // 改分辨率、编码时也会重建画面，画质面板留着，由用户自己收起。
        val keep = state.phase == Phase.Recovering && (keyboard || panel == Panel.Quality)
        if (pip || (!state.connected && !keep)) open(Panel.None)
    }
    BackHandler(enabled = panel != Panel.None) { open(Panel.None) }
    BoxWithConstraints(Modifier.fillMaxSize().background(Color.Black)) {
        val portrait = maxHeight > maxWidth && !pip
        val windowSize = constraints
        val ink = if (state.connected || state.phase == Phase.Recovering) Color(0xFF0F1117) else Color.Black
        Column(
            Modifier.fillMaxSize().background(ink)
                .then(if (portrait) Modifier.windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Top + WindowInsetsSides.Horizontal)) else Modifier)
                .then(if (keyboard) Modifier.imePadding() else Modifier),
        ) {
            val video = if (portrait) Modifier.fillMaxWidth().aspectRatio(16f / 9f) else Modifier.fillMaxWidth().weight(1f)
            // 横屏键盘只缩小可视高度，保持文字大小，把指针周围的区域移到键盘上面。
            val keyboardWidth = if (keyboard && !portrait && !pip) {
                minOf(windowSize.maxWidth.toFloat(), windowSize.maxHeight.toFloat() * state.width / state.height)
            } else 0f
            VideoPane(video.onGloballyPositioned { coords ->
                if (!pip) with(coords.boundsInWindow()) {
                    videoBounds(Rect(left.toInt(), top.toInt(), right.toInt(), bottom.toInt()))
                }
            }, input, controller, state, pip, ::open, panel, keyboardWidth)
            if (portrait) {
                if (!keyboard) PortraitPad(Modifier.weight(1f), state, input, controller, ::open, rotate)
                else Spacer(Modifier.weight(1f))
            }
            if (keyboard && (state.connected || state.phase == Phase.Recovering) && !pip) {
                Box(Modifier.navigationBarsPadding().displayCutoutPadding()) {
                    KeyStrip(input, panel == Panel.Keyboard, controller.settings.keyHaptics, state.connected) { open(Panel.None) }
                }
            }
        }
        if (pip && !state.connected) {
            Box(Modifier.fillMaxSize().background(Color.Black.copy(alpha = .78f)), contentAlignment = Alignment.Center) {
                Label(state.phase.title, 13, Color.White, bold = true)
            }
        }
        if (!pip) {
            val adjusting = panel == Panel.Quality
            // 两种状态共用这一处，面板的滚动位置才不会丢
            if ((state.phase == Phase.Playing && !keyboard) || (state.phase == Phase.Recovering && adjusting)) {
                SessionOverlay(controller, input, state, panel, ::open, rotate, showPip, openFiles, portrait)
            }
            when (state.phase) {
                Phase.Playing -> Unit
                // 面板在竖屏占下半边，提示让到上面
                Phase.Recovering -> Box(
                    Modifier.align(if (adjusting) Alignment.TopCenter else Alignment.Center).safeDrawingPadding().padding(24.dp),
                ) { Note(state.message, palette.amber) }
                else -> ConnectionPage(controller, state, diagnose)
            }
        }
    }
}

@Composable
private fun VideoPane(
    modifier: Modifier, input: InputRouter, controller: SessionController, state: SessionState,
    pip: Boolean, open: (Panel) -> Unit, panel: Panel, keyboardWidth: Float,
) {
    var right by remember { mutableStateOf<Offset?>(null) }
    var size by remember { mutableStateOf(IntSize(1, 1)) }
    LaunchedEffect(state.width, state.height, size, pip, keyboardWidth) {
        if (size.width > 0 && size.height > 0) {
            val next = input.view.copy(
                minimumFitWidth = keyboardWidth,
                screenW = size.width.toFloat(), screenH = size.height.toFloat(),
                videoW = state.width.toFloat(), videoH = state.height.toFloat(),
            ).bounded()
            input.view = if (keyboardWidth > 0f) next.focus(input.x, input.y) else next.reveal(input.x, input.y)
        }
    }
    Box(modifier.background(Color.Black).onSizeChanged { size = it }.clip(androidx.compose.ui.graphics.RectangleShape)) {
        if (!state.terminal) {
            AndroidView(
                factory = { ctx ->
                    TextureView(ctx).apply {
                        isOpaque = false
                        surfaceTextureListener = object : TextureView.SurfaceTextureListener {
                            private lateinit var output: Surface
                            override fun onSurfaceTextureAvailable(texture: SurfaceTexture, w: Int, h: Int) {
                                output = Surface(texture)
                                controller.attach(output)
                            }
                            override fun onSurfaceTextureSizeChanged(texture: SurfaceTexture, w: Int, h: Int) = Unit
                            override fun onSurfaceTextureUpdated(texture: SurfaceTexture) = Unit
                            override fun onSurfaceTextureDestroyed(texture: SurfaceTexture): Boolean {
                                controller.detach(output, texture)
                                return false
                            }
                        }
                    }
                },
                modifier = Modifier.fillMaxSize(),
                update = { view ->
                    val v = if (pip) input.view.copy(mode = ScaleMode.Fit, zoom = 1f, panX = 0f, panY = 0f, minimumFitWidth = 0f)
                        else input.view
                    val from = RectF(0f, 0f, v.screenW, v.screenH)
                    val to = RectF(v.left, v.top, v.left + v.width, v.top + v.height)
                    view.setTransform(Matrix().apply { setRectToRect(from, to, Matrix.ScaleToFit.FILL) })
                },
            )
        }
        if (state.connected && !pip) {
            AndroidView(
                factory = { RemotePad(it, input, controller.settings) },
                modifier = Modifier.fillMaxSize(),
                update = { pad ->
                    pad.settings = controller.settings
                    pad.controlling = state.mode != ControlMode.Watch && panel !in listOf(Panel.Quality, Panel.Disconnect, Panel.Mode, Panel.Monitors)
                    pad.direct = state.mode == ControlMode.Direct
                    pad.onRightClick = { x, y -> right = Offset(x, y) }
                },
            )
            if (state.preset.hud != HudStyle.Hidden && panel in listOf(Panel.None, Panel.Toolbar)) {
                Hud(state, controller) { open(Panel.Quality) }
            }
            right?.let { point -> ClickRing(point) { right = null } }
        }
        val pointer = state.mode == ControlMode.Pad || (state.mode == ControlMode.Direct && input.pointing)
        if (state.connected && !pip && state.cursorVisible && pointer) Cursor(input, state.cursor)
    }
}

@Composable
private fun Cursor(input: InputRouter, cursor: RemoteCursor?) {
    val bitmap = remember(cursor) { cursor?.bitmap?.asImageBitmap() }
    Canvas(Modifier.fillMaxSize()) {
        val v = input.view
        val x = v.left + input.x * v.width
        val y = v.top + input.y * v.height
        if (bitmap != null && cursor != null) {
            val width = (cursor.widthRatio * v.width).coerceIn(12.dp.toPx(), 70.dp.toPx())
            val scale = width / bitmap.width
            drawImage(
                bitmap, dstOffset = IntOffset((x - cursor.x * scale).roundToInt(), (y - cursor.y * scale).roundToInt()),
                dstSize = IntSize(width.roundToInt(), (bitmap.height * scale).roundToInt().coerceAtLeast(1)),
            )
        } else {
            val u = 1.dp.toPx()
            val arrow = Path().apply {
                moveTo(x, y); lineTo(x + u, y + 17 * u); lineTo(x + 6 * u, y + 12 * u)
                lineTo(x + 13 * u, y + 11 * u); close()
            }
            drawPath(arrow, Color.Black, style = Stroke(2.5f * u))
            drawPath(arrow, Color.White)
        }
    }
}

@Composable
private fun ClickRing(point: Offset, end: () -> Unit) {
    var start by remember(point) { mutableStateOf(false) }
    val animation by animateFloatAsState(if (start) 1f else 0f, tween(320), label = "right-click")
    LaunchedEffect(point) { start = true; delay(340); end() }
    Canvas(Modifier.fillMaxSize()) {
        listOf(Cyan, Violet).forEachIndexed { index, color ->
            val r = (9 + index * 6 + animation * 14).dp.toPx()
            drawRect(color.copy(1f - animation), point - Offset(r, r), Size(2 * r, 2 * r), style = Stroke(2.dp.toPx()))
        }
    }
}

@Composable
private fun PortraitPad(
    modifier: Modifier, s: SessionState, input: InputRouter, controller: SessionController,
    open: (Panel) -> Unit, rotate: () -> Unit,
) {
    val feedback = rememberKeyFeedback(controller.settings.keyHaptics)
    Column(
        modifier.fillMaxWidth().navigationBarsPadding().padding(12.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            Action(s.mode.title, Modifier.weight(1.2f), primary = true, compact = true, enabled = s.connected) {
                feedback()
                open(Panel.Mode)
            }
            val active = s.connected && s.mode != ControlMode.Watch
            Action("键盘", Modifier.weight(1f), compact = true, enabled = active) { feedback(); open(Panel.Keyboard) }
            Action("按键", Modifier.weight(1f), compact = true, enabled = active) { feedback(); open(Panel.Keys) }
            Action("旋转", Modifier.weight(1f), compact = true) { feedback(); rotate() }
        }
        Box(Modifier.weight(1f).fillMaxWidth().clip(CardShape).background(palette.block), contentAlignment = Alignment.Center) {
            Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(7.dp)) {
                Accent()
                Label(if (s.mode == ControlMode.Watch) "仅观看" else "单手触控板", 15, palette.sub, true)
                val hint = when {
                    s.mode != ControlMode.Watch -> "单指移动 · 双指滚动 · 双指轻点右键"
                    controller.settings.pinchZoom -> "双指捏合缩放画面"
                    else -> "已关闭双指缩放"
                }
                Label(hint, 12, palette.muted, lines = 2)
            }
            if (s.connected) AndroidView(
                factory = { RemotePad(it, input, controller.settings).apply { padOnly = true } },
                modifier = Modifier.fillMaxSize(),
                update = {
                    it.settings = controller.settings
                    it.controlling = s.mode != ControlMode.Watch
                },
            )
        }
        if (s.mode != ControlMode.Watch && s.connected) Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            listOf("左键" to 0, "中键" to 2, "右键" to 1).forEach { (title, button) ->
                Box(
                    Modifier.weight(if (button == 2) .7f else 1f).height(50.dp).background(palette.track, ButtonShape)
                        .pointerInput(input, button, feedback) {
                            awaitEachGesture {
                                awaitFirstDown().consume()
                                feedback()
                                input.button(button, true)
                                try { waitForUpOrCancellation() } finally { input.button(button, false) }
                            }
                        },
                    contentAlignment = Alignment.Center,
                ) { Label(title, 14, bold = true) }
            }
        }
    }
}

@Composable
private fun ConnectionPage(controller: SessionController, s: SessionState, diagnose: () -> Unit) {
    val context = LocalContext.current
    Box(Modifier.fillMaxSize().background(palette.block).safeDrawingPadding(), contentAlignment = Alignment.Center) {
        Column(
            Modifier.padding(18.dp).widthIn(max = 460.dp).fillMaxWidth().verticalScroll(rememberScrollState())
                .background(palette.canvas, CardShape).padding(20.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(16.dp),
        ) {
            Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) { PixelLogo(); Corner() }
            Label(when {
                s.terminal -> s.phase.title
                s.retry > 0 -> "正在重新连接 · ${s.retry} / 3"
                else -> "正在连接 ${s.target.name}"
            }, 19, if (s.terminal) palette.rose else palette.ink, bold = true, lines = 2)
            if (!s.terminal) Steps(listOf("联系对方", "交换地址", "打洞直连", "建立画面"), s.step)
            if (s.target.manual && !s.terminal) Note("手动 IP 连接，请确认远端电脑身份。", palette.warnText)
            Note(s.message, if (s.terminal) palette.rose else palette.sub)
            if (s.phase == Phase.Failed) {
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Action("重试", Modifier.weight(1f), Glyph.Refresh, true, onClick = controller::retry)
                    Action("网络诊断", Modifier.weight(1f), Glyph.Activity, onClick = diagnose)
                }
                TextCopy("复制诊断信息") { context.copyText("第 ${s.step + 1} 阶段 · ${s.message}") }
            }
            Action(if (s.terminal) "关闭" else "取消", onClick = controller::disconnect)
        }
    }
}

@Composable
private fun TextCopy(title: String, copy: () -> Unit) {
    androidx.compose.material3.TextButton(onClick = copy) { Label(title, color = palette.blue) }
}
