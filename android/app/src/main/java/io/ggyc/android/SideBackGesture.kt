package io.ggyc.android

import android.content.Context
import android.view.InputDevice
import android.view.MotionEvent
import android.view.ViewConfiguration
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import kotlin.math.abs
import kotlin.math.hypot

/**
 * 沉浸模式下有些系统会把第一次侧滑交给应用，自己只显示导航栏。
 * 在会话窗口识别这种情况，把手内起手的触摸始终交给把手拖动。
 * 由系统接管的序列以 CANCEL 结束，只走系统的返回回调。
 */
internal class SideBackGesture(context: Context) {
    private val density = context.resources.displayMetrics.density
    private val slop = ViewConfiguration.get(context).scaledTouchSlop
    private var direction = 0
    private var startX = 0f
    private var startY = 0f
    private var captured = false

    fun dispatch(
        e: MotionEvent, width: Int, enabled: Boolean,
        deliver: (MotionEvent) -> Boolean, handleBounds: Rect? = null, back: () -> Unit,
    ): Boolean {
        if (e.actionMasked == MotionEvent.ACTION_DOWN) {
            startX = e.x
            startY = e.y
            captured = false
            direction = when {
                !enabled || !e.isFromSource(InputDevice.SOURCE_TOUCHSCREEN) -> 0
                handleBounds?.contains(Offset(startX, startY)) == true -> 0
                startX < 18 * density -> 1
                startX > width - 18 * density -> -1
                else -> 0
            }
            return deliver(e)
        }
        if (direction == 0) return captured || deliver(e)
        if (e.actionMasked == MotionEvent.ACTION_CANCEL) {
            direction = 0
            return captured || deliver(e)
        }
        val dx = (e.x - startX) * direction
        val dy = abs(e.y - startY)
        if (!enabled || e.pointerCount > 1) {
            // 双指手势仍可从边缘开始。若子视图已取消，忽略余下事件，避免残留单击。
            direction = 0
            return captured || deliver(e)
        }
        if (!captured && hypot(dx, dy) > slop) {
            if (dx <= dy * 1.5f) {
                direction = 0
                return deliver(e)
            }
            captured = true
            val cancel = MotionEvent.obtainNoHistory(e)
            cancel.action = MotionEvent.ACTION_CANCEL
            try { deliver(cancel) } finally { cancel.recycle() }
        }
        if (e.actionMasked == MotionEvent.ACTION_UP) {
            direction = 0
            if (captured && dx >= 48 * density && dx > dy * 1.5f) back()
        }
        return captured || deliver(e)
    }
}
