package io.ggyc.android

import android.view.KeyEvent
import org.junit.Assert.*
import org.junit.Test
import kotlin.math.abs

class InputTest {
    private val sent = mutableListOf<Triple<Int, Int, Int>>()
    private val input = InputRouter({ kind, a, b -> sent.add(Triple(kind, a, b)) }, 1f)

    @Test fun printableAsciiMapsToUsHidAndUnicodeIsNotPartiallyTyped() {
        for (c in ' '..'~') assertNotNull(c.toString(), Hid.character(c))
        assertEquals(4 to false, Hid.character('a'))
        assertEquals(29 to true, Hid.character('Z'))
        assertEquals(39 to false, Hid.character('0'))
        assertEquals(31 to true, Hid.character('@'))
        assertEquals(44 to false, Hid.character(' '))
        assertEquals(45 to true, Hid.character('_'))
        assertEquals(49 to true, Hid.character('|'))
        assertEquals(51 to true, Hid.character(':'))
        assertEquals(56 to true, Hid.character('?'))
        assertEquals(40 to false, Hid.character('\n'))
        assertFalse(input.type("ok中文"))
        assertTrue(sent.isEmpty())
        assertTrue(input.type("A"))
        assertEquals(listOf(Triple(4, SHIFT, 1), Triple(4, 4, 1), Triple(4, 4, 0), Triple(4, SHIFT, 0)), sent)
    }

    @Test fun externalKeysRespectExtendedKeyCodes() {
        assertEquals(CTRL + 4, Hid.android(KeyEvent.KEYCODE_CTRL_RIGHT))
        assertEquals(39, Hid.android(KeyEvent.KEYCODE_0))
        assertEquals(69, Hid.android(KeyEvent.KEYCODE_F12))
        assertEquals(42, Hid.android(KeyEvent.KEYCODE_DEL))
        assertEquals(76, Hid.android(KeyEvent.KEYCODE_FORWARD_DEL))
        assertEquals(98, Hid.android(KeyEvent.KEYCODE_NUMPAD_0))
        assertNull(Hid.android(KeyEvent.KEYCODE_BACK))
        assertNull(Hid.android(KeyEvent.KEYCODE_HOME))
    }

    @Test fun committedTextUsesTheCurrentHostAndModifiersStillSendPhysicalKeys() {
        val text = mutableListOf<String>()
        input.textSender = { text.add(it) }
        assertTrue(input.type("手机手机 🦀 A!"))
        assertTrue(input.type("A"))
        assertTrue(input.type("A"))
        assertTrue(input.type(""))
        assertEquals(listOf("手机手机 🦀 A!", "A", "A"), text)
        assertTrue(sent.isEmpty())
        input.modifier(CTRL, 120)
        assertTrue(input.type("c"))
        assertEquals(listOf(CTRL, 6, 6, CTRL), sent.map { it.second })
        assertNull(input.latch(CTRL))
        assertTrue(input.type("电脑"))
        assertEquals("电脑", text.last())
        sent.clear()
        input.textSender = { false }
        assertFalse(input.type("a"))
        assertTrue(sent.isEmpty())
        input.textSender = null
        assertFalse(input.type("a字"))
        assertTrue(sent.isEmpty())
        assertTrue(input.type("a"))
        assertEquals(listOf(4, 4), sent.map { it.second })
    }

    @Test fun aDraftHeldBackByModifiersSaysSo() {
        val text = mutableListOf<String>()
        input.textSender = { text.add(it) }
        input.modifier(CTRL, 700)
        input.modifier(CTRL, 950)
        assertEquals("请先释放组合键，再上屏", sendDraft("你好", input))
        assertTrue(text.isEmpty())
        input.release()
        assertNull(sendDraft("你好", input))
        assertEquals(listOf("你好"), text)
    }

    // 原生端的队列一次收 1024 个事件，换行、制表要按下和抬起两个
    @Test fun multilineTextThatCannotFitTheInputQueueIsTooLong() {
        val full = "字".repeat(MAX_INPUT_LENGTH)
        assertFalse(inputTooLong(full))
        assertTrue(inputTooLong(full + "字"))
        assertFalse(inputTooLong(full.drop(2) + "\n"))
        assertTrue(inputTooLong(full.drop(1) + "\n"))
        assertTrue(inputTooLong(full.drop(1) + "\t"))
        // \r\n 只算一个回车，本来就是两个字
        assertFalse(inputTooLong(full.drop(2) + "\r\n"))
    }

    @Test fun batchedRelativeMouseMotionIsNotLost() {
        val earlier = floatArrayOf(3f, -1f, 4f)
        assertEquals(8f, totalMotion(earlier.size, { earlier[it] }, 2f), 0f)
        assertEquals(2f, totalMotion(0, { error("没有历史样本") }, 2f), 0f)
    }

    @Test fun onceReleasesAfterKeyUpAndDoubleTapLocksUntilReleased() {
        input.modifier(CTRL, 100)
        assertEquals(Latch.Once, input.latch(CTRL))
        input.tap(4)
        assertEquals(listOf(CTRL, 4, 4, CTRL), sent.map { it.second })
        assertEquals(listOf(1, 1, 0, 0), sent.map { it.third })
        assertNull(input.latch(CTRL))
        sent.clear()
        input.modifier(CTRL, 700)
        input.modifier(CTRL, 950)
        input.chord(CTRL, SHIFT, 41)
        assertEquals(Latch.Locked, input.latch(CTRL))
        assertEquals(listOf(CTRL, SHIFT, 41, 41, SHIFT), sent.map { it.second })
        input.modifier(CTRL, 1000)
        assertEquals(Triple(4, CTRL, 0), sent.last())
        assertNull(input.latch(CTRL))
    }

    @Test fun aPendingTapCannotLeaveTheMouseHeldAcrossAnotherInput() {
        fun buttons() = sent.filter { it.first == 2 }.map { it.third }
        val first = input.startTap()
        input.tap(43)
        assertEquals(listOf(1, 0), buttons())
        assertEquals(listOf(1, 2, 2, 4, 4), sent.map { it.first })
        val next = input.startTap()
        assertFalse(input.finishTap(first))
        assertTrue(input.finishTap(next))
        assertFalse(input.finishTap(next))
        input.startTap()
        input.textSender = { buttons().last() == 0 }
        assertTrue(input.type("字"))
        val cancelled = input.startTap()
        input.release()
        assertFalse(input.finishTap(cancelled, keepPressed = true))
        assertEquals(5, sent.last().first)
    }

    @Test fun cancellationReleasesAllAndClearsResidualWheelMotion() {
        input.modifier(WIN, 400)
        input.modifier(WIN, 500)
        input.scroll(0f, .6f)
        input.release()
        input.scroll(0f, .5f)
        assertNull(input.latch(WIN))
        assertEquals(Triple(5, 0, 0), sent.last())
        input.scroll(-120f, .5f)
        assertEquals(Triple(3, -120, 1), sent.last())
    }

    @Test fun directAndRelativeCoordinatesStayInsideTheWireRange() {
        input.view = Viewport(1200f, 540f)
        input.direct(120f, 0f)
        input.direct(600f, 270f)
        input.direct(1100f, 590f)
        assertEquals(listOf(Triple(1, 0, 0), Triple(1, 32768, 32768), Triple(1, 65535, 65535)), sent)
        input.relative(-3000f, 4f)
        assertEquals(Triple(1, 0, 65535), sent.last())
        input.click(1)
        assertEquals(listOf(Triple(1, 0, 65535), Triple(2, 1, 1), Triple(2, 1, 0)), sent.takeLast(3))
    }

    @Test fun keyboardPreservesTextSizeAndCentersTheCursor() {
        val full = Viewport(2400f, 1080f)
        val keyboard = full.copy(screenH = 400f, minimumFitWidth = full.width).focus(.7f, .66f)
        assertEquals(full.width, keyboard.width, .001f)
        assertEquals(200f, keyboard.top + .66f * keyboard.height, .001f)
        assertEquals(0f, keyboard.focus(.7f, .01f).top, .001f)
        assertEquals(400f, keyboard.focus(.7f, 1f).top + keyboard.height, .001f)
        assertEquals(full, keyboard.copy(screenH = 1080f, minimumFitWidth = 0f).bounded())
    }

    @Test fun resettingPinchRetainsTheSessionScaleMode() {
        for (mode in ScaleMode.entries) {
            val base = Viewport(2400f, 1080f, mode = mode)
            val enlarged = base.transform(2.5f, 955f, 450f, -180f, 95f)
            assertEquals(base, enlarged.resetZoom())
            assertEquals(base.copy(mode = ScaleMode.Fit), enlarged.resetZoom(ScaleMode.Fit))
        }
    }

    @Test fun zoomKeepsAnchorAndPansToRevealPointer() {
        val base = Viewport(1600f, 900f)
        val zoomed = base.transform(2f, 400f, 225f, 0f, 0f)
        assertEquals(.25f, (400f - zoomed.left) / zoomed.width, .001f)
        assertEquals(.25f, (225f - zoomed.top) / zoomed.height, .001f)
        val panned = zoomed.transform(8f, 800f, 400f, 8000f, -8000f)
        assertEquals(4f, panned.zoom)
        assertTrue(abs(panned.panX) <= (panned.width - panned.screenW) / 2)
        assertTrue(abs(panned.panY) <= (panned.height - panned.screenH) / 2)
        val shown = panned.reveal(.9f, .02f)
        assertTrue(shown.left + .9f * shown.width in 0f..1600f)
        assertTrue(shown.top + .02f * shown.height in 0f..900f)
        assertEquals(base, shown.transform(.01f, 0f, 0f, 0f, 0f))
    }
}
