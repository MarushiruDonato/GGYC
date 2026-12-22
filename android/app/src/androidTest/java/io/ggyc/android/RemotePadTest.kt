package io.ggyc.android

import android.os.SystemClock
import android.view.InputDevice
import android.view.MotionEvent
import androidx.compose.ui.geometry.Rect
import androidx.test.core.app.ActivityScenario
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith

/** 所有手势仅发往内存记录器，绝不注入 Android 或 Windows 的全局输入。 */
@RunWith(AndroidJUnit4::class)
class RemotePadTest {
    private val sent = mutableListOf<Triple<Int, Int, Int>>()
    private val input = InputRouter({ kind, a, b -> sent.add(Triple(kind, a, b)) }, 1f).apply {
        view = Viewport(1600f, 900f)
    }
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private lateinit var pad: RemotePad
    private var sideBack: SideBackGesture? = null
    private var handleBounds: Rect? = null
    private var backs = 0
    private var start = 0L
    private var now = SystemClock.uptimeMillis()

    private fun usePad(settings: Settings = Settings("测试"), action: () -> Unit) {
        instrumentation.runOnMainSync {
            pad = RemotePad(instrumentation.targetContext, input, settings).apply { controlling = true }
            action()
        }
    }

    private fun touch(action: Int, vararg points: Pair<Int, Int>) {
        if (action == MotionEvent.ACTION_DOWN) start = now
        val event = MotionEvent.obtain(
            start, now, action, points.size,
            Array(points.size) { i -> MotionEvent.PointerProperties().apply {
                id = i
                toolType = MotionEvent.TOOL_TYPE_FINGER
            } },
            Array(points.size) { i -> MotionEvent.PointerCoords().apply {
                x = points[i].first.toFloat()
                y = points[i].second.toFloat()
                pressure = 1f
                size = 1f
            } },
            0, 0, 1f, 1f, 0, 0, InputDevice.SOURCE_TOUCHSCREEN, 0,
        )
        try {
            assertTrue(sideBack?.dispatch(event, pad.width, true, pad::onTouchEvent, handleBounds) { backs++ }
                ?: pad.onTouchEvent(event))
        } finally { event.recycle() }
        now += 30
    }

    private fun twoFingers(movement: List<Pair<Int, Int>> = emptyList()) {
        val first = 400 to 400
        val second = 600 to 400
        touch(MotionEvent.ACTION_DOWN, first)
        touch(MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), first, second)
        if (movement.isNotEmpty()) touch(MotionEvent.ACTION_MOVE, movement[0], movement[1])
        touch(MotionEvent.ACTION_POINTER_UP or (1 shl 8), first, second)
        touch(MotionEvent.ACTION_UP, first)
        now += 400
    }

    @Test fun twoFingerTapScrollAndPinchAreDistinct() = usePad {
        twoFingers()
        assertEquals(listOf(Triple(2, 1, 1), Triple(2, 1, 0)), sent.filter { it.first == 2 })
        sent.clear()
        twoFingers(listOf(400 to 600, 600 to 600))
        assertEquals(3, sent.single().first)
        assertTrue(sent.single().third > 0)
        sent.clear()
        twoFingers(listOf(200 to 400, 800 to 400))
        assertEquals(3f, input.view.zoom)
        assertTrue(sent.isEmpty())
    }

    @Test fun doubleTapDragCancelAndWatchMode() = usePad {
        val center = 800 to 450
        touch(MotionEvent.ACTION_DOWN, center)
        touch(MotionEvent.ACTION_UP, center)
        touch(MotionEvent.ACTION_DOWN, center)
        touch(MotionEvent.ACTION_MOVE, 950 to 480)
        touch(MotionEvent.ACTION_CANCEL, 950 to 480)
        assertEquals(listOf(1, 0), sent.filter { it.first == 2 }.map { it.third })
        assertEquals(5, sent.last().first)
        pad.controlling = false
        sent.clear()
        touch(MotionEvent.ACTION_DOWN, center)
        touch(MotionEvent.ACTION_UP, center)
        twoFingers()
        twoFingers(listOf(200 to 400, 800 to 400))
        assertEquals(3f, input.view.zoom)
        assertTrue(sent.isEmpty())
    }

    @Test fun threeFingerDoubleTapResetsZoomWithoutSendingAClick() = usePad {
        input.view = input.view.copy(zoom = 2.5f, panX = 30f, panY = -60f)
        val a = 500 to 250
        val b = 800 to 250
        val c = 1100 to 250
        repeat(2) {
            touch(MotionEvent.ACTION_DOWN, a)
            touch(MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), a, b)
            touch(MotionEvent.ACTION_POINTER_DOWN or (2 shl 8), a, b, c)
            touch(MotionEvent.ACTION_MOVE, a, b, c)
            touch(MotionEvent.ACTION_POINTER_UP or (2 shl 8), a, b, c)
            touch(MotionEvent.ACTION_POINTER_UP or (1 shl 8), a, b)
            touch(MotionEvent.ACTION_UP, a)
        }
        assertEquals(1f, input.view.zoom)
        assertEquals(0f, input.view.panX)
        assertEquals(0f, input.view.panY)
        assertTrue(sent.isEmpty())
    }

    @Test fun directModeUsesAbsoluteCoordinates() = usePad {
        pad.direct = true
        touch(MotionEvent.ACTION_DOWN, 1600 to 0)
        touch(MotionEvent.ACTION_UP, 1600 to 0)
        assertEquals(Triple(1, 65535, 0), sent.first())
        pad.onWindowFocusChanged(false)
        assertEquals(listOf(1, 0), sent.filter { it.first == 2 }.map { it.third })
    }

    @Test fun singleTapReleasesOnItsOwnAndALaterTapCanStartANewDrag() {
        val firstUp = CountDownLatch(1)
        val router = InputRouter({ kind, a, b ->
            sent.add(Triple(kind, a, b))
            if (kind == 2 && b == 0) firstUp.countDown()
            true
        }, 1f)
        ActivityScenario.launch(MainActivity::class.java).use { scenario ->
            scenario.onActivity { activity ->
                pad = RemotePad(activity, router, Settings("测试")).apply { controlling = true }
                activity.setContentView(pad)
                touch(MotionEvent.ACTION_DOWN, 400 to 400)
                touch(MotionEvent.ACTION_UP, 400 to 400)
            }
            assertTrue(firstUp.await(2, TimeUnit.SECONDS))
            scenario.onActivity {
                assertEquals(listOf(1, 0), sent.filter { it.first == 2 }.map { it.third })
                now = SystemClock.uptimeMillis()
                touch(MotionEvent.ACTION_DOWN, 400 to 400)
                touch(MotionEvent.ACTION_UP, 400 to 400)
                touch(MotionEvent.ACTION_DOWN, 402 to 401)
            }
            val hold = CountDownLatch(1)
            scenario.onActivity { pad.postDelayed({ hold.countDown() }, 450) }
            assertTrue(hold.await(2, TimeUnit.SECONDS))
            scenario.onActivity {
                touch(MotionEvent.ACTION_MOVE, 480 to 470)
                assertEquals(listOf(1, 0, 1), sent.filter { it.first == 2 }.map { it.third })
                touch(MotionEvent.ACTION_UP, 500 to 470)
                assertEquals(listOf(1, 0, 1, 0), sent.filter { it.first == 2 }.map { it.third })
            }
        }
    }

    @Test fun directRightTapUsesFirstFingerEvenIfItLiftsFirstAndZoomIsOff() = usePad {
        pad.direct = true
        val rings = mutableListOf<Pair<Float, Float>>()
        pad.onRightClick = { x, y -> rings.add(x to y) }
        val a = 400 to 225
        val b = 1050 to 470
        for (firstUp in listOf(true, false)) {
            pad.settings = pad.settings.copy(pinchZoom = firstUp)
            touch(MotionEvent.ACTION_DOWN, a)
            touch(MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), a, b)
            touch(MotionEvent.ACTION_MOVE, 401 to 226, 1049 to 471)
            touch(MotionEvent.ACTION_POINTER_UP or (if (firstUp) 0 else (1 shl 8)), a, b)
            touch(MotionEvent.ACTION_UP, if (firstUp) b else a)
            assertEquals(listOf(Triple(2, 1, 1), Triple(2, 1, 0)), sent.filter { it.first == 2 })
            assertEquals(Triple(1, 16384, 16384), sent.first())
            assertEquals(400f to 225f, rings.last())
            sent.clear()
        }
        assertEquals(2, rings.size)
    }

    @Test fun directDoubleTapStaysOnFirstPixelAndRepeatedPairsStillWork() = usePad {
        pad.direct = true
        repeat(2) {
            touch(MotionEvent.ACTION_DOWN, 400 to 225)
            touch(MotionEvent.ACTION_UP, 400 to 225)
            touch(MotionEvent.ACTION_DOWN, 409 to 229)
            touch(MotionEvent.ACTION_MOVE, 407 to 228)
            touch(MotionEvent.ACTION_UP, 408 to 227)
        }
        assertEquals(List(4) { listOf(1, 0) }.flatten(), sent.filter { it.first == 2 }.map { it.third })
        assertTrue(sent.filter { it.first == 1 }.all { it == Triple(1, 16384, 16384) })
        touch(MotionEvent.ACTION_DOWN, 1200 to 450)
        touch(MotionEvent.ACTION_UP, 1200 to 450)
        assertEquals(Triple(1, 49151, 32768), sent.filter { it.first == 1 }.last())
    }

    @Test fun secondTapCanTurnIntoRightClickScrollOrDragWithoutExtraClicks() = usePad {
        pad.direct = true
        val a = 400 to 400
        fun firstTap() {
            touch(MotionEvent.ACTION_DOWN, a)
            touch(MotionEvent.ACTION_UP, a)
            sent.clear()
        }
        firstTap()
        twoFingers()
        assertEquals(listOf(Triple(2, 0, 0), Triple(2, 1, 1), Triple(2, 1, 0)), sent.filter { it.first == 2 })
        firstTap()
        twoFingers(listOf(400 to 600, 600 to 600))
        assertEquals(Triple(2, 0, 0), sent.first())
        assertEquals(3, sent.last().first)
        assertEquals(2, sent.size)
        firstTap()
        touch(MotionEvent.ACTION_DOWN, 402 to 400)
        touch(MotionEvent.ACTION_MOVE, 790 to 450)
        touch(MotionEvent.ACTION_UP, 790 to 450)
        assertEquals(listOf(1, 2), sent.map { it.first })
        assertEquals(((788f / 1600) * 65535 + .5f).toInt(), sent.first().second)
        assertEquals(Triple(2, 0, 0), sent.last())
    }

    @Test fun secondTouchCanHoldAndDragWithoutASecondMouseDownInEitherMode() = usePad {
        for (direct in listOf(true, false)) {
            pad.direct = direct
            sent.clear()
            touch(MotionEvent.ACTION_DOWN, 400 to 225)
            touch(MotionEvent.ACTION_UP, 400 to 225)
            touch(MotionEvent.ACTION_DOWN, 406 to 227)
            now += 850
            touch(MotionEvent.ACTION_MOVE, 410 to 228)
            assertEquals(listOf(1), sent.filter { it.first == 2 }.map { it.third })
            touch(MotionEvent.ACTION_MOVE, 600 to 340)
            touch(MotionEvent.ACTION_MOVE, 750 to 410)
            assertEquals(listOf(1), sent.filter { it.first == 2 }.map { it.third })
            touch(MotionEvent.ACTION_UP, 806 to 452)
            val pressed = sent.indexOf(Triple(2, 0, 1))
            assertEquals(listOf(2, 1, 1, 1, 2), sent.drop(pressed).map { it.first })
            if (direct) assertEquals(Triple(1, 32768, 32768), sent[sent.lastIndex - 1])
            assertEquals(Triple(2, 0, 0), sent.last())
        }
    }

    @Test fun coalescedDragAndCancelledHoldNeverBecomeDoubleClicks() = usePad {
        pad.direct = true
        fun start() {
            sent.clear()
            touch(MotionEvent.ACTION_DOWN, 400 to 225)
            touch(MotionEvent.ACTION_UP, 400 to 225)
            touch(MotionEvent.ACTION_DOWN, 400 to 225)
        }
        start()
        touch(MotionEvent.ACTION_UP, 800 to 450)
        assertEquals(listOf(Triple(2, 0, 1), Triple(1, 32768, 32768), Triple(2, 0, 0)), sent.takeLast(3))
        start()
        pad.onWindowFocusChanged(false)
        touch(MotionEvent.ACTION_UP, 400 to 225)
        assertEquals(listOf(1, 0), sent.filter { it.first == 2 }.map { it.third })
        start()
        pad.controlling = false
        touch(MotionEvent.ACTION_UP, 400 to 225)
        assertEquals(listOf(1, 0), sent.filter { it.first == 2 }.map { it.third })
    }

    @Test fun directCancelledOrMovingTwoFingerTapDoesNotRightClick() = usePad {
        pad.direct = true
        val a = 400 to 400
        val b = 600 to 400
        touch(MotionEvent.ACTION_DOWN, a)
        touch(MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), a, b)
        touch(MotionEvent.ACTION_CANCEL, a, b)
        touch(MotionEvent.ACTION_DOWN, a)
        touch(MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), a, b)
        touch(MotionEvent.ACTION_POINTER_UP or (1 shl 8), 400 to 600, 600 to 600)
        touch(MotionEvent.ACTION_UP, 400 to 600)
        pad.controlling = false
        twoFingers()
        assertEquals(listOf(5, 3), sent.map { it.first })
    }

    @Test fun eitherEdgeGoesBackWithoutMovingClickingOrDraggingTheDesktop() = usePad {
        pad.layout(0, 0, 2000, 910)
        sideBack = SideBackGesture(pad.context)
        for (direct in listOf(true, false)) {
            pad.direct = direct
            for ((x, end) in listOf(2 to 385, 1999 to 1650)) {
                touch(MotionEvent.ACTION_DOWN, x to 420)
                touch(MotionEvent.ACTION_MOVE, end to 425)
                touch(MotionEvent.ACTION_UP, end to 436)
            }
        }
        assertEquals(4, backs)
        assertEquals(List(4) { Triple(5, 0, 0) }, sent)
        sent.clear()
        // Android 接管侧滑会取消触摸序列，此时不能再发一次返回。
        touch(MotionEvent.ACTION_DOWN, 1 to 350)
        touch(MotionEvent.ACTION_MOVE, 260 to 350)
        touch(MotionEvent.ACTION_CANCEL, 264 to 350)
        assertEquals(4, backs)
        assertEquals(listOf(Triple(5, 0, 0)), sent)
        sent.clear()
        touch(MotionEvent.ACTION_DOWN, 350 to 450)
        touch(MotionEvent.ACTION_MOVE, 570 to 450)
        touch(MotionEvent.ACTION_UP, 570 to 450)
        assertEquals(4, backs)
        assertEquals(1, sent.single().first)
    }

    @Test fun dragStartingOnEitherHandleStaysWithTheChildEvenWhenItMovesAway() = usePad {
        pad.layout(0, 0, 2000, 910)
        sideBack = SideBackGesture(pad.context)
        for ((edge, end) in listOf(1 to 420, 1999 to 1580)) {
            handleBounds = Rect(edge - 90f, 365f, edge + 90f, 500f)
            touch(MotionEvent.ACTION_DOWN, edge to 420)
            handleBounds = null
            touch(MotionEvent.ACTION_MOVE, end to 420)
            touch(MotionEvent.ACTION_UP, end to 420)
        }
        assertEquals(0, backs)
        // 测试用内存中的触控板作为子视图，两个 MOVE 都收到且没有收到 CANCEL。
        assertEquals(listOf(1, 1), sent.map { it.first })
        handleBounds = Rect(1890f, 365f, 2000f, 500f)
        touch(MotionEvent.ACTION_DOWN, 1999 to 350)
        touch(MotionEvent.ACTION_MOVE, 1580 to 350)
        touch(MotionEvent.ACTION_UP, 1580 to 350)
        assertEquals(1, backs)
    }

    @Test fun directScrollAlreadyZoomedAndDivergingStillSendsOnlyVerticalWheel() = usePad {
        pad.direct = true
        val original = input.view.copy(zoom = 2f)
        input.view = original
        touch(MotionEvent.ACTION_DOWN, 400 to 400)
        touch(MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), 400 to 400, 600 to 400)
        touch(MotionEvent.ACTION_MOVE, 396 to 480, 618 to 499)
        touch(MotionEvent.ACTION_MOVE, 260 to 540, 778 to 558)
        touch(MotionEvent.ACTION_POINTER_UP or (1 shl 8), 260 to 540, 778 to 558)
        touch(MotionEvent.ACTION_MOVE, 275 to 555)
        touch(MotionEvent.ACTION_UP, 275 to 555)
        assertEquals(original, input.view)
        assertTrue(sent.isNotEmpty())
        assertTrue(sent.all { (kind, x, y) -> kind == 3 && x == 0 && y > 0 })
    }

    @Test fun disabledZoomKeepsNaturalDirectionPreferenceAndRightTap() =
        usePad(Settings("测试", pinchZoom = false, natural = false)) {
            twoFingers(listOf(200 to 400, 800 to 400))
            assertTrue(sent.isEmpty())
            assertEquals(1f, input.view.zoom)
            twoFingers(listOf(405 to 600, 618 to 591))
            assertTrue(sent.single().third < 0)
            sent.clear()
            twoFingers(listOf(600 to 420, 830 to 430))
            val delta = sent.single()
            assertTrue(delta.first == 3 && delta.second > 0 && delta.third == 0)
            sent.clear()
            twoFingers()
            assertEquals(listOf(1, 0), sent.filter { it.first == 2 && it.second == 1 }.map { it.third })
        }

    @Test fun existingPadReadsUpdatedPreferencesAndIgnoresTheRestOfADisabledPinch() = usePad {
        pad.settings = pad.settings.copy(pinchZoom = false)
        touch(MotionEvent.ACTION_DOWN, 400 to 400)
        touch(MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), 400 to 400, 600 to 400)
        touch(MotionEvent.ACTION_MOVE, 200 to 400, 800 to 400)
        touch(MotionEvent.ACTION_MOVE, 200 to 650, 800 to 650)
        touch(MotionEvent.ACTION_POINTER_UP or (1 shl 8), 200 to 650, 800 to 650)
        touch(MotionEvent.ACTION_UP, 200 to 650)
        assertTrue(sent.isEmpty())
        assertEquals(1f, input.view.zoom)
        twoFingers(listOf(400 to 600, 600 to 600))
        assertEquals(3, sent.single().first)
        pad.settings = pad.settings.copy(pinchZoom = true)
        twoFingers(listOf(200 to 400, 800 to 400))
        assertEquals(3f, input.view.zoom)
    }

    @Test fun edgeTouchCanBecomeScrollButACapturedSwipeCannotLeakIntoARemoteTap() = usePad {
        pad.layout(0, 0, 2000, 910)
        sideBack = SideBackGesture(pad.context)
        touch(MotionEvent.ACTION_DOWN, 1 to 410)
        touch(MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), 1 to 410, 280 to 410)
        touch(MotionEvent.ACTION_MOVE, 8 to 510, 272 to 510)
        touch(MotionEvent.ACTION_POINTER_UP or (1 shl 8), 8 to 510, 272 to 510)
        touch(MotionEvent.ACTION_UP, 8 to 510)
        assertEquals(3, sent.single().first)
        sent.clear()
        touch(MotionEvent.ACTION_DOWN, 1 to 410)
        touch(MotionEvent.ACTION_MOVE, 235 to 410)
        touch(MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), 235 to 410, 380 to 410)
        touch(MotionEvent.ACTION_POINTER_UP or (1 shl 8), 235 to 410, 380 to 410)
        touch(MotionEvent.ACTION_UP, 235 to 410)
        assertEquals(0, backs)
        assertEquals(listOf(Triple(5, 0, 0)), sent)
    }

    @Test fun magnifiedHoldAndPanDoesNotProduceInputOrChangeZoom() = usePad {
        input.view = input.view.copy(zoom = 2f)
        touch(MotionEvent.ACTION_DOWN, 400 to 400)
        touch(MotionEvent.ACTION_POINTER_DOWN or (1 shl 8), 400 to 400, 600 to 400)
        now += 390
        touch(MotionEvent.ACTION_MOVE, 480 to 460, 685 to 460)
        touch(MotionEvent.ACTION_POINTER_UP or (1 shl 8), 480 to 460, 685 to 460)
        touch(MotionEvent.ACTION_UP, 480 to 460)
        assertEquals(2f, input.view.zoom)
        assertEquals(82.5f, input.view.panX)
        assertEquals(60f, input.view.panY)
        assertTrue(sent.isEmpty())
    }
}
