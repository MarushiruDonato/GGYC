package io.ggyc.android

import android.text.InputType
import android.view.KeyEvent
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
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
        assertEquals("", getTextBeforeCursor(12, 0).toString())
        commitText("你好", 1)
        commitText("，GG 🦀", 1)
        assertEquals(listOf("你好", "你好", "，GG 🦀"), commits)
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
