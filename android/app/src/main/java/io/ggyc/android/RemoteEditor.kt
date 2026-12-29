package io.ggyc.android

import android.content.Context
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.text.Editable
import android.text.InputType
import android.text.Selection
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.ExtractedText
import android.view.inputmethod.ExtractedTextRequest
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.view.inputmethod.SurroundingText
import android.view.inputmethod.TextAttribute
import androidx.annotation.RequiresApi

internal const val IME_OPTIONS = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN or
    EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING or EditorInfo.IME_ACTION_NONE
internal const val MAX_INPUT_LENGTH = 1024

/** 原生端一次最多收 [MAX_INPUT_LENGTH] 个输入事件，超过的整段发不出去。换行、制表、退格要按下和抬起两个。 */
internal fun inputTooLong(text: String): Boolean {
    var events = 0
    var previous = ' '
    for (c in text) {
        events += when {
            c == '\n' && previous == '\r' -> 0
            c == '\n' || c == '\r' || c == '\t' || c == '\b' -> 2
            // 代理对的后一半和前一半是同一个字
            c.isLowSurrogate() -> 0
            else -> 1
        }
        previous = c
    }
    return text.length > MAX_INPUT_LENGTH || events > MAX_INPUT_LENGTH
}

// 豆包等输入法会根据光标前可删的字数决定是否连发退格。电脑端没有回传文本，
// 因此空闲时只向输入法提供一小段零宽占位。占位不进入组词、预览或发送缓冲区。
private val BACKSPACE_CONTEXT = "\u200B".repeat(8)

internal fun View.showPhoneKeyboard() {
    post {
        if (isAttachedToWindow && requestFocus()) {
            context.getSystemService(InputMethodManager::class.java).showSoftInput(this, 0)
        }
    }
}

/** 输入框只保存手机上正在组词的内容，不读取电脑输入框或剪贴板。 */
@android.annotation.SuppressLint("ViewConstructor")
internal class RemoteEditor(
    context: Context,
    private val router: InputRouter,
    private val onComposition: (String) -> Unit,
) : View(context) {
    private val ime = context.getSystemService(InputMethodManager::class.java)
    private var connection: RemoteConnection? = null
    private var sender = router.textSender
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
        outAttrs.imeOptions = IME_OPTIONS
        outAttrs.initialSelStart = BACKSPACE_CONTEXT.length
        outAttrs.initialSelEnd = BACKSPACE_CONTEXT.length
        if (Build.VERSION.SDK_INT >= 30) outAttrs.setInitialSurroundingText(BACKSPACE_CONTEXT)
        return RemoteConnection(this, router, onComposition).also {
            connection = it
            if (!ready) it.closeConnection()
        }
    }

    fun updateInputMode(ready: Boolean = true) {
        val next = router.hasModifiers || router.textSender == null
        if (physicalKeys == next && this.ready == ready && sender === router.textSender) return
        this.ready = ready
        physicalKeys = next
        sender = router.textSender
        // 暂停时让旧连接立即失效，恢复后要求系统重新绑定，避免积压的回调落到新画面。
        connection?.closeConnection()
        if (ready && isFocused) ime.restartInput(this)
    }

    fun cancelComposition() {
        connection?.cancelComposition()
    }

    fun closeInput() {
        connection?.closeConnection()
        connection = null
        clearFocus()
    }

    override fun onDetachedFromWindow() {
        closeInput()
        super.onDetachedFromWindow()
    }
}

private class RemoteConnection(
    private val view: View,
    private val router: InputRouter,
    private val onComposition: (String) -> Unit,
) : BaseInputConnection(view, true) {
    private var closed = false
    private val sender = router.textSender
    private val pending = Editable.Factory.getInstance().newEditable("").apply { Selection.setSelection(this, 0) }
    override fun getEditable(): Editable = pending
    private var contextBefore = BACKSPACE_CONTEXT
    private val idle get() = !closed && pending.isEmpty()
    private val selectionStart get() = if (idle) contextBefore.length else Selection.getSelectionStart(pending)
    private val selectionEnd get() = if (idle) contextBefore.length else Selection.getSelectionEnd(pending)

    override fun getTextBeforeCursor(length: Int, flags: Int): CharSequence? =
        if (idle) contextBefore.takeLast(length.coerceAtLeast(0)) else super.getTextBeforeCursor(length, flags)

    @RequiresApi(31)
    override fun getSurroundingText(beforeLength: Int, afterLength: Int, flags: Int): SurroundingText? {
        if (!idle) return super.getSurroundingText(beforeLength, afterLength, flags)
        val text = contextBefore.takeLast(beforeLength.coerceAtLeast(0))
        return SurroundingText(text, text.length, text.length, contextBefore.length - text.length)
    }

    // 部分语音输入法反复改写同一段 composing 文本，最后只调用 finishComposingText。
    // 稍候再处理单独的 finish，让紧接着的正式提交、取消或关闭连接优先。普通选词无延迟。
    private enum class Edit { Composing, Finished, Committed }
    private var edit = Edit.Composing
    private var batchDepth = 0
    private var monitorToken: Int? = null
    private val main = Handler(Looper.getMainLooper())
    private val finish = Runnable {
        if (!closed && batchDepth == 0 && edit == Edit.Finished) submit()
    }

    private fun snapshot() = ExtractedText().also {
        it.text = if (idle) contextBefore else pending.toString()
        it.startOffset = 0
        it.partialStartOffset = -1
        it.partialEndOffset = -1
        it.selectionStart = selectionStart
        it.selectionEnd = selectionEnd
    }

    override fun getExtractedText(request: ExtractedTextRequest?, flags: Int): ExtractedText? {
        if (closed) return null
        if (flags and InputConnection.GET_EXTRACTED_TEXT_MONITOR != 0) monitorToken = request?.token
        return snapshot()
    }

    private fun syncComposition() {
        val text = pending
        onComposition(if (edit == Edit.Finished) "" else text.toString())
        if (!closed && view.isAttachedToWindow) {
            val ime = view.context.getSystemService(InputMethodManager::class.java)
            ime.updateSelection(
                view, selectionStart, selectionEnd,
                getComposingSpanStart(text), getComposingSpanEnd(text),
            )
            monitorToken?.let { ime.updateExtractedText(view, it, snapshot()) }
        }
    }

    override fun beginBatchEdit(): Boolean {
        if (closed) return false
        batchDepth++
        return true
    }

    override fun endBatchEdit(): Boolean {
        if (closed || batchDepth == 0) return false
        if (--batchDepth == 0) publish()
        return batchDepth > 0
    }

    // BaseInputConnection 自身也会调用 begin/endBatchEdit。等最外层结束后才发送，
    // 避免一次听写中的“插入、重新选中、改写”被拆成多段写入电脑。
    private inline fun change(next: Edit, apply: () -> Boolean): Boolean {
        if (closed) return false
        batchDepth++
        try {
            if (!apply()) return false
            edit = next
        } finally {
            batchDepth--
        }
        return batchDepth != 0 || publish()
    }

    private fun publish(): Boolean {
        main.removeCallbacks(finish)
        if (pending.isEmpty()) edit = Edit.Composing
        if (edit == Edit.Committed) return submit()
        if (edit == Edit.Finished) main.postDelayed(finish, 100)
        syncComposition()
        return true
    }

    override fun setSelection(start: Int, end: Int) = change(edit) { super.setSelection(start, end) }

    override fun setComposingRegion(start: Int, end: Int) = change(Edit.Composing) {
        super.setComposingRegion(start, end)
    }

    private fun hasSelection() = Selection.getSelectionStart(pending) != Selection.getSelectionEnd(pending)

    override fun setComposingText(text: CharSequence?, newCursorPosition: Int) = change(Edit.Composing) {
        if (edit == Edit.Finished && !hasSelection()) clearComposition()
        super.setComposingText(text ?: "", newCursorPosition)
    }

    private fun clearComposition() {
        main.removeCallbacks(finish)
        edit = Edit.Composing
        removeComposingSpans(pending)
        pending.clear()
        Selection.setSelection(pending, 0)
    }

    fun cancelComposition() {
        if (closed || pending.isEmpty()) return
        clearComposition()
        syncComposition()
    }

    override fun finishComposingText(): Boolean {
        if (closed) return false
        if (edit != Edit.Composing || pending.isEmpty()) return true
        if (router.textSender == null || router.hasModifiers) {
            cancelComposition()
            return true
        }
        return change(Edit.Finished) { super.finishComposingText() }
    }

    override fun commitText(text: CharSequence?, newCursorPosition: Int) = change(Edit.Committed) {
        val value = text ?: ""
        // finish 后立刻补发整句时以正式结果为准。若只是补标点或空格，保留前面的句子。
        if (edit == Edit.Finished && !hasSelection() &&
            (value.isEmpty() || value.contentEquals(pending) || value.any { it.isLetterOrDigit() })) {
            clearComposition()
        }
        super.commitText(value, newCursorPosition)
    }

    @RequiresApi(34)
    override fun replaceText(
        start: Int, end: Int, text: CharSequence, newCursorPosition: Int, textAttribute: TextAttribute?,
    ) = change(Edit.Committed) {
        start >= 0 && end >= 0 && super.replaceText(start, end, text, newCursorPosition, textAttribute)
    }

    private fun submit(): Boolean {
        val value = pending.toString()
        val finishing = edit == Edit.Finished
        clearComposition()
        syncComposition()
        if (sender !== router.textSender) return false
        if (finishing && (router.hasModifiers || router.textSender == null)) return false
        when {
            value.isEmpty() -> return true
            inputTooLong(value) -> view.context.toast("这段文字太长，请分段输入")
            router.type(value) -> return true
            router.textSender == null -> view.context.toast("请更新电脑端 GG远程 以使用手机输入法输入中文")
            router.hasModifiers -> view.context.toast("请先释放组合键，再输入文字")
            else -> view.context.toast("文字未发送，请检查连接或分段输入")
        }
        return false
    }

    // 组词期间退格仅编辑本机的预编辑区。清空后再退格才操作远端。
    private fun delete(before: Int, after: Int, byCodePoint: Boolean): Boolean {
        if (closed || sender !== router.textSender || before < 0 || after < 0) return false
        val text = pending
        if (text.isNotEmpty()) {
            val cursor = Selection.getSelectionEnd(text).coerceIn(0, text.length)
            val left = if (byCodePoint) Character.offsetByCodePoints(text, cursor,
                -minOf(before, Character.codePointCount(text, 0, cursor))) else cursor - minOf(before, cursor)
            val right = if (byCodePoint) Character.offsetByCodePoints(text, cursor,
                minOf(after, Character.codePointCount(text, cursor, text.length))) else cursor + minOf(after, text.length - cursor)
            text.delete(left, right)
            Selection.setSelection(text, left)
            if (batchDepth == 0) publish()
        } else {
            repeat(before.coerceAtMost(64)) { router.tap(42) }
            repeat(after.coerceAtMost(64)) { router.tap(76) }
            if (before > 0) {
                // 光标必须实际变化，系统才会通知输入法刷新缓存。在耗尽前补回占位。
                contextBefore = if (contextBefore.length <= 2) BACKSPACE_CONTEXT
                    else contextBefore.dropLast(minOf(before, contextBefore.length - 2))
                if (batchDepth == 0) syncComposition()
            }
        }
        return true
    }

    override fun deleteSurroundingText(beforeLength: Int, afterLength: Int) = delete(beforeLength, afterLength, false)

    override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int) =
        delete(beforeLength, afterLength, true)

    @Suppress("DEPRECATION") // 部分输入法通过 ACTION_MULTIPLE 一次提交多个按键或一段文字。
    override fun sendKeyEvent(event: KeyEvent): Boolean {
        if (closed) return false
        val hid = Hid.android(event.keyCode)
        if (hid == 42 || hid == 76) {
            // DOWN 的 repeatCount 是累计值，MULTIPLE 才是本次的次数。每次都配对松开，
            // 输入法停止回调时立即停止，不能靠猜测按住时长在电脑上继续删除。
            val count = when (event.action) {
                KeyEvent.ACTION_DOWN -> 1
                KeyEvent.ACTION_UP -> return true
                KeyEvent.ACTION_MULTIPLE -> event.repeatCount
                else -> return false
            }
            return if (hid == 42) delete(count, 0, true) else delete(0, count, true)
        }
        if (event.action == KeyEvent.ACTION_MULTIPLE) {
            return event.characters?.let { commitText(it, 1) } ?: false
        }
        if (hid == null) return false
        val down = event.action == KeyEvent.ACTION_DOWN
        if (edit != Edit.Composing && !submit()) return false
        router.key(hid, down)
        return true
    }

    override fun performEditorAction(actionCode: Int): Boolean {
        if (closed) return false
        if (edit != Edit.Composing && !submit()) return false
        router.tap(40)
        return true
    }

    override fun closeConnection() {
        if (closed) return
        closed = true
        monitorToken = null
        clearComposition()
        onComposition("")
        super.closeConnection()
    }
}
