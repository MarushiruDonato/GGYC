package io.ggyc.android

import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.mutableStateOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.hapticfeedback.HapticFeedback
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.*
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class RemoteKeyboardTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    private val commits = mutableListOf<String>()
    private val keys = mutableListOf<Int>()
    private val ready = mutableStateOf(true)
    private var accept = true
    private var closed = false

    private fun showBar(ime: Boolean = true) {
        val input = InputRouter({ kind, _, _ -> if (kind != 5) keys.add(kind); true }, 1f)
        input.textSender = { accept && commits.add(it) }
        val activity = ui.activity
        ui.runOnUiThread {
            activity.setContentView(ComposeView(activity).apply {
                setContent {
                    GgycTheme(dark = true) {
                        Box(Modifier.fillMaxSize().imePadding().navigationBarsPadding(), contentAlignment = Alignment.BottomCenter) {
                            KeyStrip(input, ime, false, ready.value) { closed = true }
                        }
                    }
                }
            })
        }
        ui.waitForIdle()
    }

    private fun imeButton(shown: Boolean): SemanticsNodeInteraction {
        val label = if (shown) "收起输入法" else "打开输入法"
        ui.waitUntil(timeoutMillis = 8000) {
            ui.onAllNodesWithContentDescription(label).fetchSemanticsNodes().isNotEmpty()
        }
        return ui.onNodeWithContentDescription(label).assertIsDisplayed()
    }

    @Test fun hidingTheSystemKeyboardLeavesTheStripAndCanReopenTheIme() {
        showBar()
        imeButton(true)
        val activity = ui.activity
        ui.runOnIdle {
            val editor = activity.currentFocus as RemoteEditor
            editor.context.getSystemService(InputMethodManager::class.java).hideSoftInputFromWindow(editor.windowToken, 0)
        }
        imeButton(false).performClick()
        imeButton(true).performClick()
        imeButton(false)
        ui.onNodeWithText("草稿").assertIsDisplayed()
        ui.runOnIdle { assertFalse(closed) }
        ui.onNodeWithContentDescription("关闭键盘").performClick()
        ui.runOnIdle { assertTrue(closed) }
    }

    @Test fun switchingEditorsKeepsTheImeOpenAndHoldingBackspaceOnlyEditsTheDraft() {
        showBar()
        val activity = ui.activity
        imeButton(true)
        ui.onNodeWithText("草稿").performClick()
        ui.waitUntil(8000) { ui.runOnUiThread { activity.currentFocus is DraftEditor } }
        imeButton(true)
        ui.runOnIdle {
            val draft = activity.currentFocus as DraftEditor
            val ic = checkNotNull(draft.onCreateInputConnection(EditorInfo()))
            ic.commitText("待改写的句子", 1)
            repeat(12) { ic.deleteSurroundingText(1, 0) }
            assertEquals("", draft.text.toString())
            assertTrue(commits.isEmpty() && keys.isEmpty())
        }
        ui.onNodeWithText("上屏").assertIsNotEnabled()
        ui.onNodeWithText("直输").performClick()
        ui.waitUntil(8000) { ui.runOnUiThread { activity.currentFocus is RemoteEditor } }
        imeButton(true)
        ui.runOnIdle {
            val ic = (activity.currentFocus as RemoteEditor).onCreateInputConnection(EditorInfo())
            ic.deleteSurroundingText(1, 0)
            assertEquals(listOf(4, 4), keys)
            assertTrue(commits.isEmpty())
        }
    }

    @Test fun draftUsesNativeRewritesAndSubmitsOnlyTheFinalTextAfterTheUserConfirms() {
        showBar(ime = false)
        val activity = ui.activity
        imeButton(false).performClick()
        imeButton(true)
        ui.onNodeWithText("草稿").performClick()
        ui.waitUntil(8000) { ui.runOnUiThread { activity.currentFocus is DraftEditor } }
        val phrase = "下周三下午三点，在上海见。"
        ui.runOnIdle {
            val editor = activity.currentFocus as DraftEditor
            val attrs = EditorInfo()
            val ic = checkNotNull(editor.onCreateInputConnection(attrs))
            assertNotEquals(0, attrs.imeOptions and EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING)
            assertFalse(editor.isSaveEnabled)
            ic.setComposingText("下周", 1)
            ic.setComposingText("下周三下午吃饭", 1)
            ic.finishComposingText()
            ic.setSelection(0, editor.length())
            ic.commitText(phrase, 1)
            assertEquals(phrase, editor.text.toString())
        }
        imeButton(true).performClick()
        imeButton(false).performClick()
        imeButton(true)
        ui.onNodeWithText("直输").performClick()
        ui.onNodeWithText("草稿").performClick()
        ui.runOnIdle {
            assertEquals(phrase, (activity.currentFocus as DraftEditor).text.toString())
            assertTrue(commits.isEmpty() && keys.isEmpty())
            ready.value = false
        }
        ui.onNodeWithText("恢复中").assertIsNotEnabled()
        ui.runOnIdle { ready.value = true; accept = false }
        ui.onNodeWithText("上屏").performClick()
        ui.runOnIdle {
            assertEquals(phrase, (activity.currentFocus as DraftEditor).text.toString())
            assertTrue(commits.isEmpty())
            accept = true
        }
        ui.onNodeWithText("上屏").performClick()
        ui.onNodeWithText("上屏").assertIsNotEnabled()
        ui.runOnIdle {
            assertEquals(listOf(phrase), commits)
            assertEquals("", (activity.currentFocus as DraftEditor).text.toString())
            assertTrue(keys.isEmpty())
            assertFalse(closed)
        }
    }

    @Test fun eachVirtualKeyOrChordGivesOnePulseAndDisablingItKeepsTyping() {
        val pulses = mutableListOf<HapticFeedbackType>()
        val haptics = object : HapticFeedback {
            override fun performHapticFeedback(hapticFeedbackType: HapticFeedbackType) {
                pulses.add(hapticFeedbackType)
            }
        }
        val sent = mutableListOf<Int>()
        val input = InputRouter({ kind, hid, _ -> if (kind == 4) sent.add(hid); true }, 1f)
        val enabled = mutableStateOf(true)
        val activity = ui.activity
        ui.runOnUiThread {
            activity.setContentView(ComposeView(activity).apply {
                setContent {
                    GgycTheme(dark = true) {
                        CompositionLocalProvider(LocalHapticFeedback provides haptics) {
                            KeyStrip(input, ime = false, keyHaptics = enabled.value) {}
                        }
                    }
                }
            })
        }
        fun click(title: String) {
            ui.onNodeWithText(title).performClick()
            ui.waitForIdle()
        }
        click("Alt + Tab")
        assertEquals(listOf(ALT, 43, 43, ALT), sent)
        assertEquals(listOf(HapticFeedbackType.KeyboardTap), pulses)
        click("按键")
        assertEquals(2, pulses.size)
        click("Ctrl")
        assertEquals(3, pulses.size)
        click("Esc")
        assertEquals(4, pulses.size)
        assertEquals(listOf(CTRL, 41, 41, CTRL), sent.takeLast(4))
        ui.runOnIdle { enabled.value = false }
        click("Tab")
        click("组合键")
        click("Alt + Tab")
        assertEquals(4, pulses.size)
        assertEquals(listOf(43, 43, ALT, 43, 43, ALT), sent.takeLast(6))
    }
}
