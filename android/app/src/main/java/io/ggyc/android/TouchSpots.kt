package io.ggyc.android

import android.graphics.Canvas
import android.graphics.Paint
import android.view.MotionEvent

/**
 * 直触时画在手指下的圆片，代替鼠标光标。按下淡入并跟着手指走，松手后微微放大再淡出。
 * 长按生效后外圈变成青色：这时松手是右键，移动是拖拽。
 */
internal class TouchSpots(private val density: Float) {
    class Spot(val pointer: Int, var x: Float, var y: Float, val born: Long) {
        var lifted: Long? = null
        var held = false

        fun alpha(now: Long): Float {
            val shown = ((now - born).toFloat() / FADE_IN).coerceIn(0f, 1f)
            return shown * (1 - gone(now))
        }

        /** 松手后淡出到哪了，1 是已经看不见。 */
        fun gone(now: Long) = lifted?.let { ((now - it).toFloat() / FADE_OUT).coerceIn(0f, 1f) } ?: 0f
    }

    private val spots = mutableListOf<Spot>()
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG)

    val touching get() = spots.filter { it.lifted == null }

    fun track(e: MotionEvent, now: Long) {
        val index = e.actionIndex
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> {
                if (e.actionMasked == MotionEvent.ACTION_DOWN) liftAll(now)
                // 只剩一根手指时才有长按和拖拽
                spots.forEach { it.held = false }
                spots += Spot(e.getPointerId(index), e.getX(index), e.getY(index), now)
            }
            MotionEvent.ACTION_MOVE, MotionEvent.ACTION_POINTER_UP, MotionEvent.ACTION_UP -> {
                for (i in 0 until e.pointerCount) touching.find { it.pointer == e.getPointerId(i) }?.let {
                    it.x = e.getX(i)
                    it.y = e.getY(i)
                }
                if (e.actionMasked != MotionEvent.ACTION_MOVE) {
                    touching.find { it.pointer == e.getPointerId(index) }?.lifted = now
                }
            }
            MotionEvent.ACTION_CANCEL -> liftAll(now)
        }
    }

    fun hold() = touching.forEach { it.held = true }

    fun liftAll(now: Long) = touching.forEach { it.lifted = now }

    /** 返回还要不要继续画下一帧。手指按着不动时不用。 */
    fun draw(canvas: Canvas, now: Long): Boolean {
        spots.removeAll { it.gone(now) >= 1f }
        for (spot in spots) {
            val alpha = spot.alpha(now)
            val radius = RADIUS * density * ((if (spot.held) 1.15f else 1f) + .25f * spot.gone(now))
            paint.style = Paint.Style.FILL
            paint.color = argb(.5f * alpha, 0xFFFFFF)
            canvas.drawCircle(spot.x, spot.y, radius, paint)
            // 白色页面上靠这圈边看清
            paint.style = Paint.Style.STROKE
            paint.strokeWidth = (if (spot.held) 3f else 1.5f) * density
            paint.color = if (spot.held) argb(alpha, 0x22D3EE) else argb(.28f * alpha, 0)
            canvas.drawCircle(spot.x, spot.y, radius, paint)
        }
        return spots.any { it.lifted != null || now - it.born < FADE_IN }
    }

    private fun argb(alpha: Float, rgb: Int) = ((alpha * 255).toInt() shl 24) or rgb

    companion object {
        const val FADE_IN = 90L
        const val FADE_OUT = 280L
        private const val RADIUS = 15f
    }
}
