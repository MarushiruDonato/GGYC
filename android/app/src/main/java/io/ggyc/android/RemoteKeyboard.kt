package io.ggyc.android

import android.content.Context
import android.os.Build
import android.os.SystemClock
import android.text.InputType
import android.view.View
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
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
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.widget.doAfterTextChanged

private enum class EditorMode { Keys, Direct, Draft }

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

/** 把草稿发出去。返回没发出去的原因，发出去了返回 null。 */
internal fun sendDraft(value: String, input: InputRouter): String? = when {
    inputTooLong(value) -> "草稿超过 $MAX_INPUT_LENGTH 个字符，请分段上屏"
    input.hasModifiers -> "请先释放组合键，再上屏"
    input.textSender == null || !input.type(value) -> "草稿未发送，请检查连接或分段输入"
    else -> null
}

/** 让手机输入法在标准编辑框内完成听写、重写和选区编辑。这个控件没有远程按键通道。 */
@android.annotation.SuppressLint("ViewConstructor")
internal class DraftEditor(context: Context) : EditText(context) {
    init {
        inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
        imeOptions = IME_OPTIONS
        importantForAutofill = IMPORTANT_FOR_AUTOFILL_NO_EXCLUDE_DESCENDANTS
        if (Build.VERSION.SDK_INT >= 30) importantForContentCapture = IMPORTANT_FOR_CONTENT_CAPTURE_NO_EXCLUDE_DESCENDANTS
        isSaveEnabled = false
        background = null
        setPadding(0, 0, 0, 0)
        textSize = 14f
        minLines = 1
        maxLines = 2
        hint = "用输入法听写或打字"
    }

    fun submit(input: InputRouter) {
        val value = text.toString()
        if (value.isEmpty()) return
        val refused = sendDraft(value, input)
        if (refused != null) return context.toast(refused)
        setText("")
        context.getSystemService(InputMethodManager::class.java).restartInput(this)
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun KeyStrip(
    input: InputRouter, ime: Boolean, keyHaptics: Boolean, ready: Boolean = true, close: () -> Unit,
) {
    val feedback = rememberKeyFeedback(keyHaptics)
    var combo by remember(input, ime) { mutableStateOf(!ime) }
    var mode by remember(input, ime) { mutableStateOf(if (ime) EditorMode.Direct else EditorMode.Keys) }
    // 仅在本次底栏内保留。切回直输再回来仍可编辑，关闭底栏或换会话即丢弃。
    var draft by remember(input) { mutableStateOf("") }
    var editor by remember(input) { mutableStateOf<View?>(null) }
    // 浮动输入法和语音面板可能不占用窗口底部高度。
    val showing = WindowInsets.isImeVisible
    val root = LocalView.current
    fun hideIme() {
        (editor as? RemoteEditor)?.cancelComposition()
        root.windowToken?.let { root.context.getSystemService(InputMethodManager::class.java).hideSoftInputFromWindow(it, 0) }
    }
    // 直输与草稿共用一个窗口。替换编辑器只关闭旧连接，避免旧控件把新键盘一并收起。
    DisposableEffect(input, root) {
        onDispose {
            if (editor != null) hideIme()
            input.release()
        }
    }
    // 收起输入法只改变可用高度。保留底栏、输入连接和未上屏的草稿，语音面板切换时也不销毁它们。
    BackHandler { if (showing) hideIme() else close() }
    Row(
        Modifier.fillMaxWidth().background(palette.canvas.copy(.95f)).padding(2.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(3.dp),
    ) {
        Tool(
            Glyph.Keyboard, if (showing) "收起输入法" else "打开输入法", compact = true,
            background = if (showing) palette.track else palette.blue, tint = if (showing) Cyan else palette.ink,
        ) {
            feedback()
            if (showing) hideIme()
            else if (mode == EditorMode.Keys) mode = EditorMode.Direct
            else editor?.showPhoneKeyboard()
        }
        if (mode == EditorMode.Draft) {
            val colors = palette
            Action("直输", compact = true) {
                feedback()
                mode = EditorMode.Direct
            }
            AndroidView(
                factory = { context ->
                    DraftEditor(context).apply {
                        setText(draft)
                        setSelection(length())
                        doAfterTextChanged { if (editor === this) draft = it?.toString().orEmpty() }
                        editor = this
                        showPhoneKeyboard()
                    }
                },
                update = {
                    it.setTextColor(colors.ink.toArgb())
                    it.setHintTextColor(colors.muted.toArgb())
                },
                modifier = Modifier.weight(1f).background(colors.track, ButtonShape)
                    .padding(horizontal = 9.dp, vertical = 4.dp).heightIn(min = 32.dp),
                onRelease = { it.clearFocus() },
            )
            Action(if (ready) "上屏" else "恢复中", compact = true, primary = true, enabled = ready && draft.isNotEmpty()) {
                feedback()
                (editor as? DraftEditor)?.submit(input)
            }
            Tool(Glyph.Close, "关闭键盘", compact = true) { feedback(); close() }
            return@Row
        }
        if (mode == EditorMode.Direct) {
            var composing by remember(input) { mutableStateOf("") }
            AndroidView(
                factory = { RemoteEditor(it, input) { value -> composing = value }.also { v ->
                    editor = v
                    v.showPhoneKeyboard()
                } },
                update = { it.updateInputMode(ready) },
                modifier = Modifier.size(1.dp), onRelease = { it.closeInput() },
            )
            if (composing.isNotEmpty()) {
                Label(composing, 13, Cyan, modifier = Modifier.widthIn(max = 92.dp).padding(horizontal = 6.dp))
            }
        }
        if (!ready) {
            Label("画面恢复后可继续输入", 13, palette.sub, modifier = Modifier.weight(1f).padding(start = 10.dp))
            Tool(Glyph.Close, "关闭键盘", compact = true) { feedback(); close() }
            return@Row
        }
        val scroll = rememberScrollState()
        val canvas = palette.canvas
        Row(
            Modifier.weight(1f).drawWithContent {
                drawContent()
                if (scroll.canScrollForward) {
                    val left = (size.width - 14.dp.toPx()).coerceAtLeast(0f)
                    if (size.width > left) drawRect(
                        Brush.horizontalGradient(listOf(canvas.copy(alpha = 0f), canvas), left, size.width),
                        topLeft = Offset(left, 0f),
                    )
                }
            }.horizontalScroll(scroll),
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
        if (input.textSender != null) {
            Box {
                Action("草稿", compact = true, color = Cyan) {
                    feedback()
                    input.release()
                    mode = EditorMode.Draft
                }
                if (draft.isNotEmpty()) Box(Modifier.align(Alignment.TopEnd).padding(3.dp)) { Dot(Cyan, 5.dp) }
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
