package io.ggyc.android

import android.annotation.SuppressLint
import android.content.Context
import android.view.HapticFeedbackConstants
import android.view.InputDevice
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import io.ggyc.android.TwoFingerGesture.Motion
import kotlin.math.hypot

/** 全屏画面和竖屏下方触控板共用的手势识别器。多指抬起时不把余下的指头当新手势。 */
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
            if (field != value) reset()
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
            rightClick()
            if (settings.vibrate) performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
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

    private fun reset() {
        removeCallbacks(longPress)
        removeCallbacks(releaseTap)
        releaseTap.run()
        removeCallbacks(middleTap)
        if (secondTap) router.button(0, false)
        secondTap = false
        fingers = 0
        lastTap = 0
        lastTriple = 0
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
        else router.direct(x, y)
        lastX = x
        lastY = y
    }

    override fun onTouchEvent(e: MotionEvent): Boolean {
        if (e.isFromSource(InputDevice.SOURCE_MOUSE)) return mouse(e, false)
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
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
                if (!secondTap && direct && controlling) postDelayed(longPress, 400)
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                if (lifting) return true
                removeCallbacks(longPress)
                if (secondTap) router.button(0, false)
                secondTap = false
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
                } else if (!moved && !rightClicked && e.eventTime - start <= 350) {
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
                fingers = 0
            }
            MotionEvent.ACTION_CANCEL -> {
                reset()
                router.release()
            }
        }
        return true
    }

    private fun distance(e: MotionEvent) = hypot(e.getX(1) - e.getX(0), e.getY(1) - e.getY(0))

    private fun twoFingers(e: MotionEvent) {
        val cx = (e.getX(0) + e.getX(1)) / 2
        val cy = (e.getY(0) + e.getY(1)) / 2
        val current = distance(e).coerceAtLeast(1f)
        val motion = twoFinger.classify(cx, cy, current, e.eventTime, controlling, settings.pinchZoom, router.view.cropped)
        if (twoFinger.moved) moved = true
        if (motion == Motion.Pending || motion == Motion.Ignore) return
        val dx = cx - lastX
        val dy = cy - lastY
        if (motion == Motion.Pinch || motion == Motion.Pan) {
            val anchorX = if (padOnly) router.view.screenW / 2 else lastX
            val anchorY = if (padOnly) router.view.screenH / 2 else lastY
            router.view = router.view.transform(if (motion == Motion.Pinch) current / span else 1f, anchorX, anchorY, dx, dy)
        } else {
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
                if (captured) router.relative(e.x, e.y, density) else if (!padOnly) router.direct(e.x, e.y)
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
}
