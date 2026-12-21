package io.ggyc.android

import android.content.Context
import android.text.InputType
import android.text.Selection
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager

/** 输入框只保存手机上正在组词的内容，不读取电脑输入框或剪贴板。 */
@android.annotation.SuppressLint("ViewConstructor")
internal class RemoteEditor(
    context: Context,
    private val router: InputRouter,
    private val onComposition: (String) -> Unit,
) : View(context) {
    private val ime = context.getSystemService(InputMethodManager::class.java)
    private var connection: RemoteConnection? = null
    private var physicalKeys = router.hasModifiers || router.textSender == null
    private var ready = true

    init {
        isFocusable = true
        isFocusableInTouchMode = true
        importantForAutofill = IMPORTANT_FOR_AUTOFILL_NO_EXCLUDE_DESCENDANTS
        isSaveEnabled = false
    }

    override fun onCheckIsTextEditor() = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        connection?.closeConnection()
        outAttrs.inputType = if (physicalKeys) {
            // 快捷键必须立刻发出，不能让输入法把 Ctrl+C 的 C 留在候选区。
            InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or
                InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
        } else InputType.TYPE_CLASS_TEXT
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN or
            EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING or EditorInfo.IME_ACTION_NONE
        outAttrs.initialSelStart = 0
        outAttrs.initialSelEnd = 0
        return RemoteConnection(this, router, onComposition).also {
            connection = it
            if (!ready) it.closeConnection()
        }
    }

    fun updateInputMode(ready: Boolean = true) {
        val next = router.hasModifiers || router.textSender == null
        if (physicalKeys == next && this.ready == ready) return
        this.ready = ready
        physicalKeys = next
        // 暂停时让旧连接立即失效，恢复后要求系统重新绑定，避免积压的回调落到新画面。
        if (!ready) connection?.closeConnection()
        else if (isFocused) ime.restartInput(this)
    }

    fun show() {
        post {
            if (isAttachedToWindow && requestFocus()) ime.showSoftInput(this, 0)
        }
    }

    fun hide() {
        connection?.closeConnection()
        connection = null
        windowToken?.let { ime.hideSoftInputFromWindow(it, 0) }
        clearFocus()
    }

    override fun onDetachedFromWindow() {
        hide()
        super.onDetachedFromWindow()
    }
}

private class RemoteConnection(
    private val view: View,
    private val router: InputRouter,
    private val onComposition: (String) -> Unit,
) : BaseInputConnection(view, true) {
    private var closed = false
    private val pending get() = checkNotNull(editable)

    private fun syncComposition() {
        val text = pending
        onComposition(text.toString())
        if (view.isAttachedToWindow) {
            view.context.getSystemService(InputMethodManager::class.java).updateSelection(
                view, Selection.getSelectionStart(text), Selection.getSelectionEnd(text),
                getComposingSpanStart(text), getComposingSpanEnd(text),
            )
        }
    }

    override fun setComposingText(text: CharSequence?, newCursorPosition: Int): Boolean {
        if (closed) return false
        super.setComposingText(text ?: "", newCursorPosition)
        syncComposition()
        return true
    }

    private fun clearComposition() {
        if (pending.isEmpty()) return
        removeComposingSpans(pending)
        pending.clear()
        Selection.setSelection(pending, 0)
        syncComposition()
    }

    override fun finishComposingText(): Boolean {
        // 切换输入法、取消选词和收起键盘都可能触发 finish。只有 commitText 确认的文字可以上屏。
        if (closed) return false
        clearComposition()
        return true
    }

    override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
        if (closed) return false
        val value = text?.toString().orEmpty()
        clearComposition()
        when {
            value.isEmpty() -> return true
            value.length > 1024 -> view.context.toast("这段文字太长，请分段输入")
            router.type(value) -> return true
            router.textSender == null -> view.context.toast("请更新电脑端 GG远程 以使用手机输入法输入中文")
            router.hasModifiers -> view.context.toast("请先释放组合键，再输入文字")
            else -> view.context.toast("文字未发送，请检查连接或分段输入")
        }
        return false
    }

    // 组词期间退格仅编辑本机的预编辑区。清空后再退格才操作远端。
    private fun delete(before: Int, after: Int, byCodePoint: Boolean): Boolean {
        if (closed || before < 0 || after < 0) return false
        val text = pending
        if (text.isNotEmpty()) {
            val cursor = Selection.getSelectionEnd(text).coerceIn(0, text.length)
            val left = if (byCodePoint) Character.offsetByCodePoints(text, cursor,
                -minOf(before, Character.codePointCount(text, 0, cursor))) else cursor - minOf(before, cursor)
            val right = if (byCodePoint) Character.offsetByCodePoints(text, cursor,
                minOf(after, Character.codePointCount(text, cursor, text.length))) else cursor + minOf(after, text.length - cursor)
            text.delete(left, right)
            Selection.setSelection(text, left)
            syncComposition()
        } else {
            repeat(before.coerceAtMost(64)) { router.tap(42) }
            repeat(after.coerceAtMost(64)) { router.tap(76) }
        }
        return true
    }

    override fun deleteSurroundingText(beforeLength: Int, afterLength: Int) = delete(beforeLength, afterLength, false)

    override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int) =
        delete(beforeLength, afterLength, true)

    @Suppress("DEPRECATION") // Android 8/9 上仍有输入法通过 ACTION_MULTIPLE 提交文本。
    override fun sendKeyEvent(event: KeyEvent): Boolean {
        if (closed) return false
        if (event.action == KeyEvent.ACTION_MULTIPLE) {
            return event.characters?.let { commitText(it, 1) } ?: false
        }
        val down = event.action == KeyEvent.ACTION_DOWN
        val hid = Hid.android(event.keyCode) ?: return false
        if (hid == 42 || hid == 76) {
            if (!down) return true
            return if (hid == 42) delete(1, 0, true) else delete(0, 1, true)
        }
        router.key(hid, down)
        return true
    }

    override fun performEditorAction(actionCode: Int): Boolean {
        if (closed) return false
        router.tap(40)
        return true
    }

    override fun closeConnection() {
        if (closed) return
        closed = true
        clearComposition()
        super.closeConnection()
    }
}
