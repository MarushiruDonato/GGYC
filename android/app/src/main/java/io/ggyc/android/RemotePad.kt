package io.ggyc.android

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Canvas
import android.os.SystemClock
import android.view.HapticFeedbackConstants
import android.view.InputDevice
import android.view.MotionEvent
import android.view.VelocityTracker
import android.view.View
import android.view.ViewConfiguration
import android.widget.OverScroller
import io.ggyc.android.TwoFingerGesture.Motion
import kotlin.math.abs
import kotlin.math.hypot

/** 一个事件里合并的几次相对移动加起来。 */
internal inline fun totalMotion(history: Int, historical: (Int) -> Float, current: Float): Float {
    var total = current
    for (i in 0 until history) total += historical(i)
    return total
}

/**
 * 全屏画面和竖屏下方触控板共用的手势识别器。多指抬起时不把余下的指头当新手势。
 *
 * 直触像在平板上一样操作：单指滑动滚动手指下的内容，松手后带惯性。长按后松手是右键，按住再移动是拖拽。
 */
@SuppressLint("ViewConstructor", "ClickableViewAccessibility")
internal class RemotePad(
    context: Context,
    private val router: InputRouter,
    initialSettings: Settings,
) : View(context) {
    var settings = initialSettings
        set(value) {
            if (field.hardwareInput && !value.hardwareInput) releaseCapture()
            field = value
        }
    var direct = false
        set(value) {
            if (field != value) {
                reset()
                router.pointing = false
            }
            field = value
        }
    var padOnly = false
    var controlling = false
        set(value) {
            if (field && !value) {
                reset()
                releaseCapture()
            }
            field = value
        }
    var onRightClick: (Float, Float) -> Unit = { _, _ -> }
    private val density = resources.displayMetrics.density
    private val slop = ViewConfiguration.get(context).scaledTouchSlop
    val spots = TouchSpots(density)
    private val twoFinger = TwoFingerGesture(slop.toFloat(), density)
    private var start = 0L
    private var downX = 0f
    private var downY = 0f
    private var lastX = 0f
    private var lastY = 0f
    private var span = 0f
    private var fingers = 0
    private var lifting = false
    private var moved = false
    private var secondTap = false
    private var pendingTap: InputRouter.Tap? = null
    private var rightClicked = false
    /** 直触单指滑动选定的滚动方向，抬手前不变。 */
    private var scrolling: Motion? = null
    /** 直触长按已经生效，等着看是松手还是拖动。 */
    private var held = false
    private var dragging = false
    /** 这次触摸按停了惯性滚动，不能再当成点击。 */
    private var caught = false
    private var tracker: VelocityTracker? = null
    private val scroller = OverScroller(context)
    private var flingAt = 0
    private var flingModified = false
    private var lastTap = 0L
    private var tapX = 0f
    private var tapY = 0f
    private var lastTriple = 0L
    private var mouseButtons = 0
    private var captureRequested = false
    private var captureSuspended = false
    private var mouseHintShown = false

    init {
        isFocusable = true
        isFocusableInTouchMode = true
    }

    private fun rightClick() {
        // 直触以第一根手指为准。另一根手指放在哪一侧、谁先抬起，都不会改变落点。
        if (direct) router.direct(downX, downY)
        router.click(1)
        rightClicked = true
        if (direct) onRightClick(downX, downY)
    }

    private val longPress = Runnable {
        if (controlling && direct && fingers == 1 && !secondTap && !moved) {
            held = true
            spots.hold()
            invalidate()
            router.direct(downX, downY)
            onRightClick(downX, downY)
            if (settings.vibrate) performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
        }
    }
    private val fling = object : Runnable {
        override fun run() {
            // 滚动途中按下或松开 Ctrl 会变成缩放
            if (scroller.isFinished || router.hasModifiers != flingModified || !scroller.computeScrollOffset()) return stopFling()
            val at = if (scrolling == Motion.WheelX) scroller.currX else scroller.currY
            scrollBy((at - flingAt).toFloat())
            flingAt = at
            postOnAnimation(this)
        }
    }
    private val releaseTap = Runnable {
        router.finishTap(pendingTap)
        pendingTap = null
    }
    private val middleTap = Runnable {
        if (controlling) router.click(2)
        lastTriple = 0
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        if (spots.draw(canvas, SystemClock.uptimeMillis())) postInvalidateOnAnimation()
    }

    private fun reset() {
        spots.liftAll(SystemClock.uptimeMillis())
        invalidate()
        removeCallbacks(longPress)
        removeCallbacks(releaseTap)
        releaseTap.run()
        removeCallbacks(middleTap)
        letGo()
        stopFling()
        tracker?.recycle()
        tracker = null
        fingers = 0
        lastTap = 0
        lastTriple = 0
    }

    /** 松开正在拖动的左键，放弃还没定下来的长按。 */
    private fun letGo() {
        if (secondTap || dragging) router.button(0, false)
        secondTap = false
        dragging = false
        held = false
    }

    private fun stopFling() {
        removeCallbacks(fling)
        scroller.forceFinished(true)
    }

    /** 内容跟着手指走。画面放大后手指移动同样的距离，滚得相应少一些。 */
    private fun scrollBy(pixels: Float) {
        if (scrolling == Motion.WheelX) router.scroll(-pixels * WHEEL_PER_SCREEN / router.view.height, 0f)
        else router.scroll(0f, pixels * WHEEL_PER_SCREEN / router.view.height)
    }

    /** 直触的单指滑动：没有长按过是滚动，长按过是拖拽。 */
    private fun slide(x: Float, y: Float) {
        if (held) {
            if (!dragging) {
                dragging = true
                router.button(0, true)
            }
            router.direct(x, y)
            return
        }
        if (scrolling == null) {
            scrolling = if (abs(x - downX) > abs(y - downY) * 1.25f) Motion.WheelX else Motion.WheelY
            // 滚轮作用在光标所在的窗口
            router.direct(downX, downY)
        }
        scrollBy(if (scrolling == Motion.WheelX) x - lastX else y - lastY)
    }

    private fun startFling() {
        val tracker = tracker ?: return
        val limits = ViewConfiguration.get(context)
        tracker.computeCurrentVelocity(1000, limits.scaledMaximumFlingVelocity.toFloat())
        val speed = if (scrolling == Motion.WheelX) tracker.xVelocity else tracker.yVelocity
        if (abs(speed) < limits.scaledMinimumFlingVelocity) return
        flingAt = 0
        flingModified = router.hasModifiers
        val (vx, vy) = if (scrolling == Motion.WheelX) speed.toInt() to 0 else 0 to speed.toInt()
        scroller.fling(0, 0, vx, vy, Int.MIN_VALUE, Int.MAX_VALUE, Int.MIN_VALUE, Int.MAX_VALUE)
        postOnAnimation(fling)
    }

    override fun onDetachedFromWindow() {
        reset()
        releaseCapture()
        super.onDetachedFromWindow()
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        if (!hasWindowFocus) reset()
        super.onWindowFocusChanged(hasWindowFocus)
    }

    private fun moveFinger(x: Float, y: Float) {
        if (!moved && hypot(x - downX, y - downY) > slop) {
            moved = true
            removeCallbacks(longPress)
        }
        if (fingers != 1 || !controlling || !moved || (x == lastX && y == lastY)) return
        if (!direct) router.relative(x - lastX, y - lastY, density)
        else if (secondTap) router.direct(tapX + x - downX, tapY + y - downY)
        else slide(x, y)
        lastX = x
        lastY = y
    }

    override fun onTouchEvent(e: MotionEvent): Boolean {
        if (e.isFromSource(InputDevice.SOURCE_MOUSE)) return mouse(e, false)
        if (e.actionMasked == MotionEvent.ACTION_DOWN) {
            tracker?.recycle()
            tracker = VelocityTracker.obtain()
        }
        tracker?.addMovement(e)
        if (e.actionMasked == MotionEvent.ACTION_DOWN) router.pointing = !direct
        if (direct && controlling) {
            spots.track(e, SystemClock.uptimeMillis())
            invalidate()
        }
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                caught = !scroller.isFinished
                stopFling()
                scrolling = null
                fingers = 1
                start = e.eventTime
                downX = e.x
                downY = e.y
                lastX = downX
                lastY = downY
                moved = false
                lifting = false
                rightClicked = false
                val radius = if (direct) 16 * density else 36 * density
                val sameSpot = hypot(e.x - tapX, e.y - tapY) <= radius
                removeCallbacks(releaseTap)
                val withinTime = start - lastTap in 0L..ViewConfiguration.getDoubleTapTimeout().toLong()
                // 第二次按下不发新的按键。Windows 有些控件在第二次按下时就会打开文件。
                secondTap = controlling && withinTime && sameSpot && router.finishTap(pendingTap, keepPressed = true)
                if (!secondTap) router.finishTap(pendingTap)
                pendingTap = null
                lastTap = 0
                // 单击等到 UP 再定位，双指滚动或侧滑返回的首指不会先把远端光标移走。
                if (!secondTap && !caught && direct && controlling) postDelayed(longPress, 400)
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                if (lifting) return true
                removeCallbacks(longPress)
                letGo()
                scrolling = null
                fingers = maxOf(fingers, e.pointerCount)
                if (e.pointerCount == 2) {
                    span = distance(e).coerceAtLeast(1f)
                    lastX = (e.getX(0) + e.getX(1)) / 2
                    lastY = (e.getY(0) + e.getY(1)) / 2
                    twoFinger.begin(lastX, lastY, span, e.eventTime)
                } else if (e.pointerCount == 3) {
                    // 三指时从第一指测位移，不再与此前的双指中心比较。
                    downX = e.x
                    downY = e.y
                }
            }
            MotionEvent.ACTION_MOVE -> {
                if (lifting || fingers != e.pointerCount || rightClicked) return true
                if (fingers == 2) twoFingers(e) else moveFinger(e.x, e.y)
            }
            MotionEvent.ACTION_POINTER_UP -> {
                // 有的设备把最后一段位移合并到抬手事件，不能把这类滑动当成轻点。
                if (!lifting && fingers == 2 && !moved && !rightClicked) twoFingers(e)
                lifting = true
            }
            MotionEvent.ACTION_UP -> {
                removeCallbacks(longPress)
                if (secondTap) {
                    // 最后一次位移可能只在 UP 上。先送达落点再松手，拖动不补第二击。
                    moveFinger(e.x, e.y)
                    router.button(0, false)
                    if (!moved && controlling && e.eventTime - start <= 350) router.click(0)
                } else if (direct && controlling && fingers == 1 && (slid(e) || held)) {
                    if (dragging) router.button(0, false)
                    else if (held) router.click(1)
                    else startFling()
                } else if (!moved && !caught && !rightClicked && e.eventTime - start <= 350) {
                    when (fingers) {
                        1 -> if (controlling) {
                            if (direct) router.direct(e.x, e.y)
                            pendingTap = router.startTap()
                            lastTap = e.eventTime
                            tapX = e.x
                            tapY = e.y
                            postDelayed(releaseTap, ViewConfiguration.getDoubleTapTimeout().toLong())
                        }
                        2 -> if (controlling) rightClick()
                        3 -> if (lastTriple != 0L && e.eventTime - lastTriple < 320) {
                            removeCallbacks(middleTap)
                            lastTriple = 0
                            router.view = router.view.resetZoom()
                        } else {
                            lastTriple = e.eventTime
                            postDelayed(middleTap, 320)
                        }
                    }
                }
                secondTap = false
                dragging = false
                held = false
                fingers = 0
            }
            MotionEvent.ACTION_CANCEL -> {
                reset()
                router.release()
            }
        }
        return true
    }

    /** 有的设备把最后一段位移合并到抬手事件，先补上再看这次有没有滑动。 */
    private fun slid(e: MotionEvent): Boolean {
        moveFinger(e.x, e.y)
        return moved
    }

    private fun distance(e: MotionEvent) = hypot(e.getX(1) - e.getX(0), e.getY(1) - e.getY(0))

    private fun twoFingers(e: MotionEvent) {
        val cx = (e.getX(0) + e.getX(1)) / 2
        val cy = (e.getY(0) + e.getY(1)) / 2
        val current = distance(e).coerceAtLeast(1f)
        val motion = twoFinger.classify(cx, cy, current, e.eventTime, controlling, settings.pinchZoom, router.view.cropped, panAtOnce = direct)
        if (twoFinger.moved) moved = true
        if (motion == Motion.Pending || motion == Motion.Ignore) return
        val dx = cx - lastX
        val dy = cy - lastY
        if (motion == Motion.Pinch || motion == Motion.Pan) {
            val anchorX = if (padOnly) router.view.screenW / 2 else lastX
            val anchorY = if (padOnly) router.view.screenH / 2 else lastY
            router.view = router.view.transform(if (motion == Motion.Pinch) current / span else 1f, anchorX, anchorY, dx, dy)
        } else {
            if (direct && scrolling == null) {
                scrolling = motion
                router.direct(downX, downY)
            }
            val speed = (if (settings.natural) 3f else -3f) / density
            if (motion == Motion.WheelX) router.scroll(-dx * speed, 0f)
            else router.scroll(0f, dy * speed)
        }
        span = current
        lastX = cx
        lastY = cy
    }

    override fun onGenericMotionEvent(event: MotionEvent): Boolean =
        if (event.isFromSource(InputDevice.SOURCE_MOUSE)) mouse(event, false)
        else super.onGenericMotionEvent(event)

    override fun onCapturedPointerEvent(event: MotionEvent) = mouse(event, true)

    override fun onPointerCaptureChange(hasCapture: Boolean) {
        super.onPointerCaptureChange(hasCapture)
        captureRequested = hasCapture
        if (!hasCapture) {
            router.release()
            mouseButtons = 0
        }
    }

    fun suspendCapture() {
        captureSuspended = true
        releaseCapture()
    }

    private fun releaseCapture() {
        if (hasPointerCapture()) releasePointerCapture()
        captureRequested = false
        mouseButtons = 0
    }

    private fun mouse(e: MotionEvent, captured: Boolean): Boolean {
        if (!controlling || !settings.hardwareInput) return false
        router.pointing = true
        if (!captured && captureSuspended) {
            if (e.actionMasked != MotionEvent.ACTION_DOWN) return false
            captureSuspended = false
        }
        if (!captured && !captureRequested && hasWindowFocus()) {
            requestFocus()
            requestPointerCapture()
            captureRequested = true
            if (!mouseHintShown) {
                mouseHintShown = true
                context.toast("外接鼠标直通已开启，按返回键释放")
            }
        }
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> if (!captured && !padOnly) router.direct(e.x, e.y)
            MotionEvent.ACTION_SCROLL -> router.scroll(
                e.getAxisValue(MotionEvent.AXIS_HSCROLL) * 120,
                e.getAxisValue(MotionEvent.AXIS_VSCROLL) * 120,
            )
            MotionEvent.ACTION_MOVE, MotionEvent.ACTION_HOVER_MOVE ->
                if (captured) relativeMove(e) else if (!padOnly) router.direct(e.x, e.y)
            MotionEvent.ACTION_CANCEL -> { router.release(); mouseButtons = 0; return true }
        }
        val buttons = intArrayOf(MotionEvent.BUTTON_PRIMARY, MotionEvent.BUTTON_SECONDARY,
            MotionEvent.BUTTON_TERTIARY, MotionEvent.BUTTON_BACK, MotionEvent.BUTTON_FORWARD)
        val changed = mouseButtons xor e.buttonState
        buttons.forEachIndexed { index, mask ->
            if (changed and mask != 0) router.button(index, e.buttonState and mask != 0)
        }
        mouseButtons = e.buttonState
        return true
    }

    private fun relativeMove(e: MotionEvent) {
        // 鼠标的相对位移在合并的样本之间不累加。触摸板被捕获后报的是绝对坐标，不能加。
        val history = if (e.isFromSource(InputDevice.SOURCE_MOUSE_RELATIVE)) e.historySize else 0
        router.relative(
            totalMotion(history, e::getHistoricalX, e.x),
            totalMotion(history, e::getHistoricalY, e.y),
            density,
        )
    }

    private companion object {
        /** 手指划过整个画面的高度对应多少滚轮量，120 为一格。1080p 的网页大致跟手。 */
        const val WHEEL_PER_SCREEN = 1300f
    }
}
