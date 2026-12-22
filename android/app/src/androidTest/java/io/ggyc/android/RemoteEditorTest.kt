package io.ggyc.android

import android.os.Build
import android.text.InputType
import android.view.KeyEvent
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.ExtractedTextRequest
import android.view.inputmethod.InputConnection
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.filters.SdkSuppress
import androidx.test.platform.app.InstrumentationRegistry
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class RemoteEditorTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val commits = mutableListOf<String>()
    private val keys = mutableListOf<Pair<Int, Int>>()
    private var preview = ""
    private val input = InputRouter({ kind, key, down -> if (kind == 4) keys.add(key to down); true }, 1f)
    private val attrs = EditorInfo()
    private lateinit var editor: RemoteEditor

    private fun editorTest(test: InputConnection.() -> Unit) = instrumentation.runOnMainSync {
        input.textSender = { commits.add(it) }
        editor = RemoteEditor(instrumentation.targetContext, input) { preview = it }
        val connection = editor.onCreateInputConnection(attrs)
        try {
            connection.test()
        } finally {
            connection.closeConnection()
        }
    }

    private fun InputConnection.checkIdleContext(): Int {
        val context = getTextBeforeCursor(128, 0).toString()
        assertTrue(context.isNotEmpty() && context.all { it == '\u200B' })
        assertEquals("", getTextBeforeCursor(0, 0).toString())
        assertEquals("", getTextAfterCursor(128, 0).toString())
        val snapshot = checkNotNull(getExtractedText(ExtractedTextRequest(), 0))
        assertEquals(context, snapshot.text.toString())
        assertEquals(context.length, snapshot.selectionStart)
        assertEquals(context.length, snapshot.selectionEnd)
        if (Build.VERSION.SDK_INT >= 31) {
            val slice = checkNotNull(getSurroundingText(1, 32, 0))
            assertEquals(context.takeLast(1), slice.text.toString())
            assertEquals(1, slice.selectionStart)
            assertEquals(context.length, slice.offset + slice.selectionEnd)
        }
        assertEquals("", preview)
        return context.length
    }

    @Test fun candidatesStayLocalUntilCommittedAndIdenticalCommitsAreNotMerged() = editorTest {
        assertEquals(InputType.TYPE_CLASS_TEXT, attrs.inputType)
        assertNotEquals(0, attrs.imeOptions and EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING)
        beginBatchEdit()
        setComposingText("ni", 1)
        setComposingText("nihao", 1)
        endBatchEdit()
        assertEquals("nihao", getTextBeforeCursor(12, 0).toString())
        assertEquals("nihao", preview)
        assertTrue(commits.isEmpty() && keys.isEmpty())
        assertTrue(commitText("你好", 1))
        finishComposingText()
        assertEquals("", preview)
        checkIdleContext()
        commitText("你好", 1)
        commitText("，GG 🦀", 1)
        assertEquals(listOf("你好", "你好", "，GG 🦀"), commits)
        assertTrue(keys.isEmpty())
    }

    @Test fun dictationCanFinishTheLastRevisionWithoutAnExplicitCommit() {
        val delivered = CountDownLatch(1)
        lateinit var ic: InputConnection
        instrumentation.runOnMainSync {
            input.textSender = { commits.add(it); delivered.countDown(); true }
            editor = RemoteEditor(instrumentation.targetContext, input) { preview = it }
            ic = editor.onCreateInputConnection(attrs)
            ic.setComposingText("今天", 1)
            ic.setComposingText("今天会下鱼", 1)
            ic.setComposingText("今天会下雨。", 1)
            assertEquals("今天会下雨。", preview)
            assertTrue(commits.isEmpty())
            ic.finishComposingText()
            ic.finishComposingText()
        }
        try {
            assertTrue("听写结束后未上屏", delivered.await(2, TimeUnit.SECONDS))
            instrumentation.runOnMainSync {
                assertEquals(listOf("今天会下雨。"), commits)
                assertTrue(keys.isEmpty())
                assertEquals("", preview)
            }
        } finally {
            instrumentation.runOnMainSync { ic.closeConnection() }
        }
    }

    @Test fun localDictationCanReadItsOwnSelectionAndReviseASubrange() = editorTest {
        val request = ExtractedTextRequest().apply { token = 12 }
        setComposingText("今天吃米反", 1)
        val draft = checkNotNull(getExtractedText(request, InputConnection.GET_EXTRACTED_TEXT_MONITOR))
        assertEquals("今天吃米反", draft.text.toString())
        assertEquals(5, draft.selectionStart)
        assertEquals(5, draft.selectionEnd)
        setComposingRegion(4, 5)
        setComposingText("饭", 1)
        assertEquals("今天吃米饭", getTextBeforeCursor(32, 0).toString())
        assertTrue(commits.isEmpty())
        commitText("饭。", 1)
        assertEquals(listOf("今天吃米饭。"), commits)
        checkIdleContext()
        assertTrue(keys.isEmpty())
    }

    @Test fun nestedDictationBatchCanRewriteEarlierWordsBeforeAnyRemoteInput() = editorTest {
        beginBatchEdit()
        commitText("周一开会", 1)
        beginBatchEdit()
        setSelection(0, 2)
        commitText("周五", 1)
        endBatchEdit()
        assertTrue(commits.isEmpty())
        assertEquals("周五开会", getExtractedText(ExtractedTextRequest(), 0)?.text.toString())
        endBatchEdit()
        assertEquals(listOf("周五开会"), commits)
        assertTrue(keys.isEmpty())
    }

    @Test fun explicitCommitSupersedesFinishButRepeatedSelectionsAndPunctuationAreKept() = editorTest {
        setComposingText("语音输如", 1)
        finishComposingText()
        commitText("语音输入", 1)
        commitText("语音输入", 1)
        setComposingText("你好", 1)
        finishComposingText()
        commitText("。", 1)
        setComposingText("不要发送", 1)
        finishComposingText()
        commitText("", 1)
        setComposingText("回车前", 1)
        finishComposingText()
        performEditorAction(EditorInfo.IME_ACTION_DONE)
        assertEquals(listOf("语音输入", "语音输入", "你好。", "回车前"), commits)
        assertEquals(listOf(40 to 1, 40 to 0), keys)
    }

    @Test fun cancelHideOrConnectionChangeInvalidatesUnsubmittedDictation() {
        val delivered = CountDownLatch(1)
        instrumentation.runOnMainSync {
            input.textSender = { commits.add(it) }
            editor = RemoteEditor(instrumentation.targetContext, input) { preview = it }
            val old = editor.onCreateInputConnection(attrs)
            old.setComposingText("按下收起", 1)
            old.finishComposingText()
            editor.cancelComposition()
            old.checkIdleContext()
            old.setComposingText("上次会话", 1)
            old.finishComposingText()
            input.textSender = { commits.add(it); delivered.countDown(); true }
            editor.updateInputMode()
            assertFalse(old.commitText("迟到的结果", 1))
            assertNull(old.getExtractedText(ExtractedTextRequest(), 0))
            val next = editor.onCreateInputConnection(attrs)
            next.setComposingText("新会话", 1)
            next.finishComposingText()
        }
        assertTrue(delivered.await(2, TimeUnit.SECONDS))
        instrumentation.runOnMainSync {
            editor.closeInput()
            assertEquals(listOf("新会话"), commits)
            assertTrue(keys.isEmpty())
        }
    }

    @SdkSuppress(minSdkVersion = 34)
    @Test fun replaceTextSubmitsTheCorrectedDraftOnNewAndroid() = editorTest {
        setComposingText("一份测试。", 1)
        assertTrue(replaceText(1, 2, "次", 1, null))
        finishComposingText()
        assertEquals(listOf("一次测试。"), commits)
        assertEquals("", preview)
        assertTrue(keys.isEmpty())
    }

    @Test fun backspaceEditsTheCandidateBeforeItCanDeleteAnythingRemote() = editorTest {
        setComposingText("pinn", 1)
        deleteSurroundingText(1, 0)
        assertEquals("pin", preview)
        setComposingText("拼🦀", 1)
        deleteSurroundingTextInCodePoints(1, 0)
        assertEquals("拼", preview)
        sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DEL))
        sendKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_DEL))
        assertEquals("", preview)
        assertTrue(commits.isEmpty() && keys.isEmpty())
        deleteSurroundingText(1, 0)
        deleteSurroundingTextInCodePoints(0, 1)
        performEditorAction(EditorInfo.IME_ACTION_DONE)
        assertEquals(listOf(42, 76, 40).flatMap { listOf(it to 1, it to 0) }, keys)
    }

    @Test fun backspaceRemainsAvailableAcrossLongHoldsWithoutSendingTheIdleContext() = editorTest {
        var cursor = checkIdleContext()
        assertEquals(cursor, attrs.initialSelStart)
        assertEquals(cursor, attrs.initialSelEnd)
        if (Build.VERSION.SDK_INT >= 30) {
            assertEquals(getTextBeforeCursor(128, 0), attrs.getInitialTextBeforeCursor(128, 0)?.toString())
        }
        // 豆包先查光标前文本，光标到头就不再发送按键。每次删除都应能收到新的选区。
        repeat(80) {
            assertTrue(sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DEL)))
            assertTrue(sendKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_DEL)))
            val next = checkIdleContext()
            assertNotEquals(cursor, next)
            cursor = next
        }
        assertEquals(List(80) { listOf(42 to 1, 42 to 0) }.flatten(), keys)
        assertTrue(commits.isEmpty())
        setComposingText("ni", 1)
        assertEquals("ni", getTextBeforeCursor(128, 0).toString())
        assertEquals("ni", preview)
        commitText("你", 1)
        checkIdleContext()
        assertEquals(listOf("你"), commits)
        assertEquals(160, keys.size)
    }

    @Test fun repeatedBackspaceCallbacksSendExactlyOnePairPerDeletion() = editorTest {
        commitText("一二三四五六七八九十", 1)
        beginBatchEdit()
        repeat(3) { assertTrue(deleteSurroundingText(1, 0)) }
        assertTrue(deleteSurroundingTextInCodePoints(2, 0))
        endBatchEdit()
        // ACTION_DOWN 的 repeatCount 是累计次数，每个回调只代表本次退格。
        repeat(4) { n ->
            assertTrue(sendKeyEvent(KeyEvent(10L, 10L + n * 50, KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DEL, n)))
        }
        assertTrue(sendKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_DEL)))
        assertEquals(List(9) { listOf(42 to 1, 42 to 0) }.flatten(), keys)
        assertEquals(listOf("一二三四五六七八九十"), commits)
        editor.updateInputMode(ready = false)
        assertFalse(deleteSurroundingText(1, 0))
        assertFalse(sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DEL)))
        assertEquals(18, keys.size)
    }

    @Suppress("DEPRECATION")
    @Test fun batchedDeleteKeyEventsKeepTheDirectionAndRespectComposition() = editorTest {
        fun multiple(key: Int, count: Int) = sendKeyEvent(KeyEvent(10L, 10L, KeyEvent.ACTION_MULTIPLE, key, count))
        setComposingText("拼🦀", 1)
        assertTrue(multiple(KeyEvent.KEYCODE_DEL, 3))
        assertEquals("", preview)
        assertTrue(keys.isEmpty())
        assertTrue(multiple(KeyEvent.KEYCODE_DEL, 3))
        assertTrue(multiple(KeyEvent.KEYCODE_FORWARD_DEL, 2))
        assertEquals(listOf(42, 42, 42, 76, 76).flatMap { listOf(it to 1, it to 0) }, keys)
        assertTrue(commits.isEmpty())
    }

    @Test fun closedOrReplacedConnectionsCannotSubmitToTheNextEditor() = editorTest {
        setComposingText("ni", 1)
        finishComposingText()
        assertEquals("", preview)
        setComposingText("not sent", 1)
        val next = editor.onCreateInputConnection(EditorInfo())
        assertFalse(commitText("过期", 1))
        assertFalse(deleteSurroundingText(1, 0))
        assertFalse(performEditorAction(EditorInfo.IME_ACTION_GO))
        assertEquals("", preview)
        next.commitText("新", 1)
        next.setComposingText("pending", 1)
        next.closeConnection()
        assertFalse(next.commitText("过期", 1))
        assertEquals(listOf("新"), commits)
        assertTrue(keys.isEmpty())
        assertEquals("", preview)
    }

    @Test fun twoFastSoftKeyboardKeyPairsAreForwarded() = editorTest {
        repeat(2) {
            sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER))
            sendKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER))
        }
        assertEquals(listOf(40 to 1, 40 to 0, 40 to 1, 40 to 0), keys)
    }

    @Test fun shortcutsAndLegacyHostsUseImmediateKeyMode() = editorTest {
        input.modifier(CTRL, 100)
        editor.updateInputMode()
        val shortcut = editor.onCreateInputConnection(attrs)
        assertNotEquals(0, attrs.inputType and InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS)
        shortcut.commitText("c", 1)
        assertEquals(listOf(CTRL to 1, 6 to 1, 6 to 0, CTRL to 0), keys)
        editor.updateInputMode()
        editor.onCreateInputConnection(attrs).commitText("中文", 1)
        assertEquals(InputType.TYPE_CLASS_TEXT, attrs.inputType)
        assertEquals(listOf("中文"), commits)
        input.textSender = null
        editor.updateInputMode()
        val legacy = editor.onCreateInputConnection(attrs)
        assertNotEquals(0, attrs.inputType and InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS)
        legacy.commitText("aa", 1)
        assertEquals(listOf(4 to 1, 4 to 0, 4 to 1, 4 to 0), keys.takeLast(4))
        legacy.closeConnection()
    }

    @Test fun recoveringVideoDiscardsPendingInputAndRequiresAFreshConnection() = editorTest {
        setComposingText("pending", 1)
        editor.updateInputMode(ready = false)
        assertEquals("", preview)
        assertFalse(commitText("过期", 1))
        val paused = editor.onCreateInputConnection(EditorInfo())
        assertFalse(paused.commitText("暂停", 1))
        editor.updateInputMode(ready = true)
        assertFalse(paused.commitText("迟到", 1))
        val fresh = editor.onCreateInputConnection(EditorInfo())
        assertTrue(fresh.commitText("恢复", 1))
        assertEquals(listOf("恢复"), commits)
        fresh.closeConnection()
    }
}
