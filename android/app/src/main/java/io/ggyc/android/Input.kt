package io.ggyc.android

import android.view.KeyEvent
import androidx.compose.runtime.*
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt
import kotlin.math.sqrt

internal data class Viewport(
    val screenW: Float = 1f,
    val screenH: Float = 1f,
    val videoW: Float = 1920f,
    val videoH: Float = 1080f,
    val mode: ScaleMode = ScaleMode.Fit,
    val minimumFitWidth: Float = 0f,
    val zoom: Float = 1f,
    val panX: Float = 0f,
    val panY: Float = 0f,
) {
    private val scale = zoom * when (mode) {
        ScaleMode.Fit -> max(minimumFitWidth / videoW, min(screenW / videoW, screenH / videoH))
        ScaleMode.Fill -> max(screenW / videoW, screenH / videoH)
        ScaleMode.Native -> 1f
    }
    val width = videoW * scale
    val height = videoH * scale
    val left = (screenW - width) / 2 + panX
    val top = (screenH - height) / 2 + panY
    val cropped = width > screenW + 1 || height > screenH + 1

    fun resetZoom(mode: ScaleMode = this.mode) = copy(mode = mode, zoom = 1f, panX = 0f, panY = 0f)

    fun bounded(): Viewport {
        val dx = max(0f, (width - screenW) / 2)
        val dy = max(0f, (height - screenH) / 2)
        return copy(
            panX = if (dx == 0f) 0f else panX.coerceIn(-dx, dx),
            panY = if (dy == 0f) 0f else panY.coerceIn(-dy, dy),
        )
    }

    fun transform(factor: Float, cx: Float, cy: Float, dx: Float, dy: Float): Viewport {
        val next = (zoom * factor).coerceIn(1f, 4f)
        val ratio = next / zoom
        return copy(
            zoom = next,
            panX = panX * ratio + (cx - screenW / 2) * (1 - ratio) + dx,
            panY = panY * ratio + (cy - screenH / 2) * (1 - ratio) + dy,
        ).bounded()
    }

    fun focus(x: Float, y: Float) =
        copy(panX = (.5f - x) * width, panY = (.5f - y) * height).bounded()

    fun reveal(x: Float, y: Float): Viewport {
        fun shift(position: Float, size: Float): Float {
            val margin = size * .08f
            return position.coerceIn(margin, size - margin) - position
        }
        return copy(
            panX = panX + shift(left + x * width, screenW),
            panY = panY + shift(top + y * height, screenH),
        ).bounded()
    }
}

internal const val CTRL = 0xe0
internal const val SHIFT = 0xe1
internal const val ALT = 0xe2
internal const val WIN = 0xe3

/** USB HID keyboard page。外接键盘、快捷键和旧版主机使用物理键码。 */
internal object Hid {
    fun android(code: Int): Int? = when (code) {
        in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z -> 4 + code - KeyEvent.KEYCODE_A
        in KeyEvent.KEYCODE_1..KeyEvent.KEYCODE_9 -> 30 + code - KeyEvent.KEYCODE_1
        KeyEvent.KEYCODE_0 -> 39
        KeyEvent.KEYCODE_ENTER -> 40
        KeyEvent.KEYCODE_ESCAPE -> 41
        KeyEvent.KEYCODE_DEL -> 42
        KeyEvent.KEYCODE_TAB -> 43
        KeyEvent.KEYCODE_SPACE -> 44
        KeyEvent.KEYCODE_MINUS -> 45
        KeyEvent.KEYCODE_EQUALS -> 46
        KeyEvent.KEYCODE_LEFT_BRACKET -> 47
        KeyEvent.KEYCODE_RIGHT_BRACKET -> 48
        KeyEvent.KEYCODE_BACKSLASH -> 49
        KeyEvent.KEYCODE_SEMICOLON -> 51
        KeyEvent.KEYCODE_APOSTROPHE -> 52
        KeyEvent.KEYCODE_GRAVE -> 53
        KeyEvent.KEYCODE_COMMA -> 54
        KeyEvent.KEYCODE_PERIOD -> 55
        KeyEvent.KEYCODE_SLASH -> 56
        KeyEvent.KEYCODE_CAPS_LOCK -> 57
        in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 -> 58 + code - KeyEvent.KEYCODE_F1
        KeyEvent.KEYCODE_SYSRQ -> 70
        KeyEvent.KEYCODE_SCROLL_LOCK -> 71
        KeyEvent.KEYCODE_INSERT -> 73
        KeyEvent.KEYCODE_MOVE_HOME -> 74
        KeyEvent.KEYCODE_PAGE_UP -> 75
        KeyEvent.KEYCODE_FORWARD_DEL -> 76
        KeyEvent.KEYCODE_MOVE_END -> 77
        KeyEvent.KEYCODE_PAGE_DOWN -> 78
        KeyEvent.KEYCODE_DPAD_RIGHT -> 79
        KeyEvent.KEYCODE_DPAD_LEFT -> 80
        KeyEvent.KEYCODE_DPAD_DOWN -> 81
        KeyEvent.KEYCODE_DPAD_UP -> 82
        KeyEvent.KEYCODE_NUM_LOCK -> 83
        KeyEvent.KEYCODE_NUMPAD_DIVIDE -> 84
        KeyEvent.KEYCODE_NUMPAD_MULTIPLY -> 85
        KeyEvent.KEYCODE_NUMPAD_SUBTRACT -> 86
        KeyEvent.KEYCODE_NUMPAD_ADD -> 87
        KeyEvent.KEYCODE_NUMPAD_ENTER -> 88
        in KeyEvent.KEYCODE_NUMPAD_1..KeyEvent.KEYCODE_NUMPAD_9 -> 89 + code - KeyEvent.KEYCODE_NUMPAD_1
        KeyEvent.KEYCODE_NUMPAD_0 -> 98
        KeyEvent.KEYCODE_NUMPAD_DOT -> 99
        KeyEvent.KEYCODE_MENU -> 101
        KeyEvent.KEYCODE_CTRL_LEFT -> CTRL
        KeyEvent.KEYCODE_SHIFT_LEFT -> SHIFT
        KeyEvent.KEYCODE_ALT_LEFT -> ALT
        KeyEvent.KEYCODE_META_LEFT -> WIN
        KeyEvent.KEYCODE_CTRL_RIGHT -> CTRL + 4
        KeyEvent.KEYCODE_SHIFT_RIGHT -> SHIFT + 4
        KeyEvent.KEYCODE_ALT_RIGHT -> ALT + 4
        KeyEvent.KEYCODE_META_RIGHT -> WIN + 4
        else -> null
    }

    private const val plain = "1234567890\n\u001b\b\t -=[]\\ ;'\u0060,./"
    private const val shifted = "!@#$%^&*()     _+{}| :\"~<>?"
    fun character(c: Char): Pair<Int, Boolean>? {
        if (c in 'a'..'z') return (4 + (c - 'a')) to false
        if (c in 'A'..'Z') return (4 + (c - 'A')) to true
        val idx = plain.indexOf(c)
        if (idx >= 0) return (30 + idx) to false
        val shift = shifted.indexOf(c)
        return if (shift >= 0) (30 + shift) to true else null
    }
}

internal enum class Latch { Once, Locked }

internal class InputRouter(
    private val send: (Int, Int, Int) -> Boolean,
    var sensitivity: Float,
) {
    var x by mutableFloatStateOf(.5f)
        private set
    var y by mutableFloatStateOf(.5f)
        private set
    var view by mutableStateOf(Viewport())
    /** 直触时不画光标，除非最后用的是外接鼠标或竖屏下方的触控板。 */
    var pointing by mutableStateOf(false)
    // 只有当前会话的主机明确支持 Unicode 输入时才设置，重连后重新协商。
    var textSender: ((String) -> Boolean)? by mutableStateOf(null)
    private val modifiers = mutableStateMapOf<Int, Latch>()
    val hasModifiers get() = modifiers.isNotEmpty()
    private var lastModifier = 0
    private var lastPress = 0L
    private var wheelX = 0f
    private var wheelY = 0f

    // 第一次轻点立即按下。短暂保留这次按压，第二次触摸可以接手拖动。
    // 另一块触控区域、按键或滚轮先来时，必须在它的输入之前松开。
    class Tap
    private var heldTap: Tap? = null

    fun startTap(): Tap {
        button(0, true)
        return Tap().also { heldTap = it }
    }

    fun finishTap(tap: Tap? = heldTap, keepPressed: Boolean = false): Boolean {
        if (tap == null || tap !== heldTap) return false
        heldTap = null
        if (!keepPressed) send(2, 0, 0)
        return true
    }

    fun direct(px: Float, py: Float) {
        move((px - view.left) / view.width, (py - view.top) / view.height, false)
    }

    fun relative(dx: Float, dy: Float, density: Float = 1f) {
        val speed = sqrt(dx * dx + dy * dy) / density
        val gain = sensitivity * (.85f + (speed / 16).coerceAtMost(1.7f))
        move(x + dx * gain / view.width, y + dy * gain / view.height, true)
    }

    private fun move(toX: Float, toY: Float, reveal: Boolean) {
        finishTap()
        x = toX.coerceIn(0f, 1f)
        y = toY.coerceIn(0f, 1f)
        if (reveal && view.cropped) view = view.reveal(x, y)
        send(1, (x * 65535).roundToInt(), (y * 65535).roundToInt())
    }

    fun button(button: Int, down: Boolean) {
        finishTap()
        if (down) move(x, y, false)
        send(2, button, if (down) 1 else 0)
    }

    fun click(button: Int) { button(button, true); button(button, false) }

    fun scroll(dx: Float, dy: Float) {
        finishTap()
        wheelX += dx
        wheelY += dy
        val ix = wheelX.toInt().coerceIn(-32768, 32767)
        val iy = wheelY.toInt().coerceIn(-32768, 32767)
        if (ix == 0 && iy == 0) return
        wheelX -= ix
        wheelY -= iy
        send(3, ix, iy)
    }

    fun key(hid: Int, down: Boolean) {
        finishTap()
        send(4, hid, if (down) 1 else 0)
        if (!down && hid !in 0xe0..0xe7) {
            modifiers.filterValues { it == Latch.Once }.keys.toList().forEach {
                send(4, it, 0)
                modifiers.remove(it)
            }
        }
    }

    fun tap(hid: Int) { key(hid, true); key(hid, false) }
    fun latch(hid: Int) = modifiers[hid]

    fun modifier(hid: Int, now: Long) {
        when {
            modifiers[hid] == null -> {
                key(hid, true)
                modifiers[hid] = Latch.Once
            }
            modifiers[hid] == Latch.Once && lastModifier == hid && now - lastPress in 0..340 ->
                modifiers[hid] = Latch.Locked
            else -> {
                key(hid, false)
                modifiers.remove(hid)
            }
        }
        lastPress = now
        lastModifier = hid
    }

    fun chord(vararg keys: Int) {
        val held = keys.filterNot { modifiers.containsKey(it) }
        held.forEach { key(it, true) }
        held.asReversed().forEach { key(it, false) }
    }

    fun type(text: CharSequence): Boolean {
        if (text.isEmpty()) return true
        finishTap()
        // Ctrl+C 等是按键而非文字。未知主机只走原来的 HID 路径，先检查整段，避免只发出英文前缀。
        if (modifiers.isEmpty()) textSender?.let { return it(text.toString()) }
        val keys = text.map { Hid.character(it) ?: return false }
        keys.forEach { (hid, shift) ->
            if (shift) chord(SHIFT, hid) else tap(hid)
        }
        return true
    }

    fun release() {
        heldTap = null
        modifiers.clear()
        lastModifier = 0
        wheelX = 0f
        wheelY = 0f
        send(5, 0, 0)
    }
}
