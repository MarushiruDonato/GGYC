package io.ggyc.android

import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.mutableStateOf
import androidx.compose.ui.hapticfeedback.HapticFeedback
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class RemoteKeyboardTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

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
