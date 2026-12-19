package io.ggyc.android

import io.ggyc.android.TwoFingerGesture.Motion
import org.junit.Assert.*
import org.junit.Test
import kotlin.math.hypot

class TwoFingerGestureTest {
    private val gesture = TwoFingerGesture(8f, 1f).apply { begin(0f, 0f, 100f, 0) }

    @Test fun parallelStrokesWithDifferentSpeedsNeverPinch() {
        // 左右手、不同密度和指距。有一根手指先走时，指距可能比起始值变化 20% 以上。
        for (density in listOf(1f, 2.625f, 3.25f, 4f)) {
            val g = TwoFingerGesture(8 * density, density)
            for (gap in listOf(55f, 110f, 260f)) {
                for (speed in listOf(0f, .2f, .85f, 1f, 1.5f)) {
                    for (direction in listOf(-1, 1)) {
                        g.begin(0f, 0f, gap * density, 0)
                        var motion = Motion.Pending
                        for (i in 1..18) {
                            val a = direction * i * 4f
                            val b = a * speed
                            val length = hypot(2f, gap + b - a)
                            motion = g.classify(
                                1f * density, (a + b) * density / 2, length * density, i * 16L,
                                control = true, pinchEnabled = true, cropped = true,
                            )
                            assertTrue(motion == Motion.Pending || motion == Motion.WheelY)
                        }
                        assertEquals(Motion.WheelY, motion)
                    }
                }
            }
        }
    }

    @Test fun firstIntentLocksEvenWhenSpanLaterDrifts() {
        assertEquals(Motion.Pending, gesture.classify(1f, 2f, 106f, 8, true, true, false))
        assertFalse(gesture.moved)
        assertEquals(Motion.WheelY, gesture.classify(3f, 10f, 110f, 16, true, true, false))
        assertEquals(Motion.WheelY, gesture.classify(80f, 30f, 260f, 780, true, true, true))
        gesture.begin(0f, 0f, 110f, 800)
        assertEquals(Motion.WheelX, gesture.classify(28f, 2f, 100f, 820, true, true, true))
    }

    @Test fun opposingMotionMustExceedNoiseAndThenStaysPinched() {
        for (sign in listOf(-1, 1)) {
            gesture.begin(0f, 0f, 100f, 0)
            assertEquals(Motion.Pending, gesture.classify(3f, 1f, 100f + 11 * sign, 22, true, true, false))
            assertTrue(gesture.moved)
            assertEquals(Motion.Pinch, gesture.classify(4f, 2f, 100f + 28 * sign, 55, true, true, false))
            assertEquals(Motion.Pinch, gesture.classify(20f, 120f, 105f, 650, true, true, true))
        }
    }

    @Test fun disabledPinchNeverBecomesZoomOrATap() {
        for (control in listOf(true, false)) {
            gesture.begin(0f, 0f, 100f, 0)
            assertEquals(Motion.Ignore, gesture.classify(0f, 1f, 250f, 60, control, false, false))
            assertTrue(gesture.moved)
            assertEquals(Motion.Ignore, gesture.classify(85f, 80f, 205f, 120, control, false, false))
        }
        gesture.begin(0f, 0f, 100f, 0)
        assertEquals(Motion.WheelY, gesture.classify(0f, 20f, 110f, 500, true, false, true))
    }

    @Test fun quickDragScrollsEvenIfCroppedAndRestingBothFingersPans() {
        assertEquals(Motion.WheelY, gesture.classify(0f, 15f, 115f, 50, true, true, true))
        gesture.begin(0f, 0f, 100f, 100)
        assertEquals(Motion.Pending, gesture.classify(1f, 2f, 102f, 250, true, true, true))
        assertEquals(Motion.Pan, gesture.classify(0f, 25f, 101f, 500, true, true, true))
        gesture.begin(0f, 0f, 100f, 500)
        assertEquals(Motion.WheelY, gesture.classify(0f, 20f, 100f, 990, true, true, false))
        gesture.begin(0f, 0f, 100f, 1000)
        assertEquals(Motion.Pan, gesture.classify(0f, 25f, 100f, 1020, false, true, true))
    }
}
