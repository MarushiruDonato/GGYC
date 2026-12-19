package io.ggyc.android

import android.content.Context
import android.os.SystemClock
import android.text.InputType
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView

// 只由 AndroidView 创建，输入路由由当前会话注入。
@android.annotation.SuppressLint("ViewConstructor")
private class RemoteEditor(context: Context, val router: InputRouter) : View(context) {
    init {
        isFocusable = true
        isFocusableInTouchMode = true
        importantForAutofill = IMPORTANT_FOR_AUTOFILL_NO_EXCLUDE_DESCENDANTS
    }

    override fun onCheckIsTextEditor() = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or
            InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN or
            EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING or EditorInfo.IME_ACTION_NONE
        return object : BaseInputConnection(this, false) {
            override fun setComposingText(text: CharSequence?, newCursorPosition: Int) = true

            override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
                if (text != null && !router.type(text)) context.toast("请切换到英文键盘，用远程电脑的输入法输入中文")
                return true
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                val code = Hid.android(event.keyCode) ?: return false
                router.key(code, event.action == KeyEvent.ACTION_DOWN)
                return true
            }

            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                repeat(beforeLength.coerceIn(0, 64)) { router.tap(42) }
                repeat(afterLength.coerceIn(0, 64)) { router.tap(76) }
                return true
            }

            override fun performEditorAction(actionCode: Int): Boolean {
                router.tap(40)
                return true
            }
        }
    }

    fun show() {
        requestFocus()
        post { if (isAttachedToWindow) context.getSystemService(InputMethodManager::class.java).showSoftInput(this, 0) }
    }

    fun hide() {
        context.getSystemService(InputMethodManager::class.java).hideSoftInputFromWindow(windowToken, 0)
        clearFocus()
    }
}

private val keys = listOf(
    "Esc" to 41, "Tab" to 43, "Ctrl" to CTRL, "Alt" to ALT, "Shift" to SHIFT, "Win" to WIN,
    "←" to 80, "↑" to 82, "↓" to 81, "→" to 79, "Del" to 76, "Home" to 74, "End" to 77,
    "PgUp" to 75, "PgDn" to 78,
) + (1..12).map { "F$it" to 57 + it }

private val chords = listOf(
    "Alt + Tab" to intArrayOf(ALT, 43),
    "Win + D" to intArrayOf(WIN, 7),
    "Win + E" to intArrayOf(WIN, 8),
    "Win + R" to intArrayOf(WIN, 21),
    "Win + L" to intArrayOf(WIN, 15),
    "Ctrl + Shift + Esc" to intArrayOf(CTRL, SHIFT, 41),
    "Ctrl + A" to intArrayOf(CTRL, 4),
    "Ctrl + C" to intArrayOf(CTRL, 6),
    "Ctrl + V" to intArrayOf(CTRL, 25),
    "Alt + F4" to intArrayOf(ALT, 61),
)

// 在界面层按一次操作反馈一次。组合键包含多个 HID 事件，系统输入法和外接键盘自行处理反馈。
@Composable
internal fun rememberKeyFeedback(enabled: Boolean): () -> Unit {
    val feedback = LocalHapticFeedback.current
    return remember(feedback, enabled) {
        { if (enabled) feedback.performHapticFeedback(HapticFeedbackType.KeyboardTap) }
    }
}

@Composable
internal fun KeyStrip(input: InputRouter, ime: Boolean, keyHaptics: Boolean, close: () -> Unit) {
    val feedback = rememberKeyFeedback(keyHaptics)
    var combo by remember { mutableStateOf(!ime) }
    val density = androidx.compose.ui.platform.LocalDensity.current
    val showing = WindowInsets.ime.getBottom(density) > 0
    var previouslyVisible by remember { mutableStateOf(false) }
    LaunchedEffect(showing) {
        if (ime && showing) previouslyVisible = true
        if (ime && !showing && previouslyVisible) close()
    }
    DisposableEffect(Unit) { onDispose { input.release() } }
    BackHandler(onBack = close)
    Row(
        Modifier.fillMaxWidth().background(palette.canvas.copy(.95f)).padding(2.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (ime) {
            AndroidView(
                factory = { RemoteEditor(it, input).also { v -> v.show() } },
                modifier = Modifier.size(1.dp), onRelease = { it.hide() },
            )
        }
        Row(
            Modifier.weight(1f).horizontalScroll(rememberScrollState()),
            verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            if (combo) {
                chords.forEach { (title, ids) ->
                    Action(title, compact = true, background = palette.track) {
                        feedback()
                        input.chord(*ids)
                    }
                }
            } else {
                keys.forEach { (title, hid) ->
                    val latch = input.latch(hid)
                    Box(
                        Modifier.height(36.dp).widthIn(min = 40.dp).clip(ButtonShape)
                            .background(if (latch != null) palette.blue else palette.track)
                            .clickable {
                                feedback()
                                if (hid in CTRL..WIN) input.modifier(hid, SystemClock.elapsedRealtime()) else input.tap(hid)
                            }.padding(horizontal = 8.dp), contentAlignment = Alignment.Center,
                    ) {
                        Label(title, 12, bold = true)
                        if (latch == Latch.Locked) Box(Modifier.align(Alignment.TopEnd).padding(top = 4.dp)) { Dot(Cyan, 4.dp) }
                    }
                }
            }
        }
        Action(if (combo) "按键" else "组合键", compact = true, primary = true) {
            feedback()
            combo = !combo
        }
        Tool(Glyph.Release, "释放全部按键", compact = true) { feedback(); input.release() }
        Tool(Glyph.Close, "关闭键盘", compact = true) { feedback(); close() }
    }
}
