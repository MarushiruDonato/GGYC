package io.ggyc.android

import kotlin.math.abs
import kotlin.math.hypot

/** 先区分双指平移和捏合。手指未抬起时不改变已经选定的动作。 */
internal class TwoFingerGesture(private val slop: Float, private val density: Float) {
    enum class Motion { Pending, WheelY, WheelX, Pan, Pinch, Ignore }

    private var startX = 0f
    private var startY = 0f
    private var startSpan = 0f
    private var startTime = 0L
    private var motion = Motion.Pending
    var moved = false
        private set

    fun begin(x: Float, y: Float, span: Float, time: Long) {
        startX = x
        startY = y
        startSpan = span
        startTime = time
        motion = Motion.Pending
        moved = false
    }

    fun classify(
        x: Float, y: Float, span: Float, time: Long,
        control: Boolean, pinchEnabled: Boolean, cropped: Boolean, panAtOnce: Boolean = false,
    ): Motion {
        if (motion != Motion.Pending) return motion
        val dx = abs(x - startX)
        val dy = abs(y - startY)
        val travel = hypot(dx, dy)
        val spread = abs(span - startSpan)
        if (travel < slop && spread < slop) return Motion.Pending
        val held = !moved && time - startTime >= 360L
        moved = true

        // 两指同向时，指距变化不会超过中心位移的两倍。多留一些余量，避免一指先动触发缩放。
        val separating = spread > travel * 2.25f
        val pinchThreshold = maxOf(2 * slop, 16 * density, (startSpan * .10f).coerceAtMost(32 * density))
        // 直触已经用单指滚动，放大后双指滑动直接平移，不用先停一下。
        motion = when {
            separating && spread >= pinchThreshold -> if (pinchEnabled) Motion.Pinch else Motion.Ignore
            separating || travel < slop -> Motion.Pending
            !control || (cropped && (panAtOnce || (pinchEnabled && held))) -> Motion.Pan
            dx > dy * 1.25f -> Motion.WheelX
            else -> Motion.WheelY
        }
        return motion
    }
}
