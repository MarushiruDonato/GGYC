package io.ggyc.android

import android.Manifest
import android.app.PictureInPictureParams
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.graphics.Rect
import android.os.Build
import android.os.Bundle
import android.os.SystemClock
import android.util.Rational
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.WindowManager
import android.widget.Toast
import android.window.OnBackInvokedCallback
import android.window.OnBackInvokedDispatcher
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.*
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.ime
import androidx.compose.ui.platform.LocalDensity
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat

class SessionActivity : ComponentActivity() {
    private val session get() = (application as GgycApp).session
    private lateinit var input: InputRouter
    private val sideBack by lazy { SideBackGesture(this) }
    private var backDeadline = 0L
    private var backHint: Toast? = null
    private var pip by mutableStateOf(false)
    private val supportsPip by lazy { packageManager.hasSystemFeature(PackageManager.FEATURE_PICTURE_IN_PICTURE) }
    private var videoRect by mutableStateOf<Rect?>(null)
    private val notifications = registerForActivityResult(ActivityResultContracts.RequestPermission()) { }

    /** 屏幕刷新得越快，解好的画面等得越短，偶尔挤在一起的两帧也能很快错开。 */
    private fun preferHighRefresh() {
        window.attributes = window.attributes.apply {
            @Suppress("DEPRECATION") val display = windowManager.defaultDisplay
            val now = display.mode
            preferredDisplayModeId = display.supportedModes
                .filter { it.physicalWidth == now.physicalWidth && it.physicalHeight == now.physicalHeight }
                .maxByOrNull { it.refreshRate }?.modeId ?: 0
        }
    }

    /** 折叠屏展开后是另一块屏幕，刷新率要重新选。 */
    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        preferHighRefresh()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (session.state == null) {
            finish()
            return
        }
        enableEdgeToEdge()
        preferHighRefresh()
        input = session.router
        pip = isInPictureInPictureMode
        setContent {
            val s = session.state
            if (s == null) {
                LaunchedEffect(Unit) { finish() }
                return@setContent
            }
            LaunchedEffect(s.connected, pip, videoRect) {
                if (supportsPip && !pip && !isFinishing) {
                    setPictureInPictureParams(pipParams(s.connected))
                }
            }
            LaunchedEffect(s.phase, pip, session.settings.stayAwake) {
                if (s.connected && !pip && session.settings.stayAwake) {
                    window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                } else {
                    window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                }
                if (s.connected && !pip) {
                    immersive()
                } else {
                    if (s.terminal) bars().show(WindowInsetsCompat.Type.systemBars())
                    input.release()
                }
            }
            // 直连建立后就按会话方向布局，恢复画面时无需等到首帧再旋转。
            LaunchedEffect(s.linked, pip, session.landscape) {
                if (s.linked && !pip) {
                    val orientation = if (session.landscape) ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
                        else ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT
                    if (requestedOrientation != orientation) requestedOrientation = orientation
                }
            }
            BackHandler { leaveScreen(s) }
            // Android 13+ 从画中画返回时，系统输入法偶尔会保留已隐藏的返回回调。
            // 仅在键盘收起的全屏会话中，将手势交给本页的 Compose 返回栈。
            if (Build.VERSION.SDK_INT >= 33 && !pip && WindowInsets.ime.getBottom(LocalDensity.current) == 0) {
                DisposableEffect(Unit) {
                    val back = OnBackInvokedCallback { onBackPressedDispatcher.onBackPressed() }
                    onBackInvokedDispatcher.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_OVERLAY, back)
                    onDispose { onBackInvokedDispatcher.unregisterOnBackInvokedCallback(back) }
                }
            }
            GgycTheme(dark = s.connected || s.phase == Phase.Recovering) {
                SessionScreen(session, s, input, pip, ::showPip, ::rotate, ::diagnose, ::openFiles) { videoRect = it }
            }
        }
        askNotifications(notifications)
    }

    private fun bars() = WindowCompat.getInsetsController(window, window.decorView)

    override fun dispatchTouchEvent(event: MotionEvent): Boolean {
        val view = window.decorView
        val enabled = !pip && view.width > view.height && session.state?.connected == true
        return sideBack.dispatch(
            event, view.width, enabled,
            deliver = { super.dispatchTouchEvent(it) },
            handleBounds = if (enabled) session.handle.bounds else null,
            back = { onBackPressedDispatcher.onBackPressed() },
        )
    }

    private fun immersive() {
        bars().apply {
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            hide(WindowInsetsCompat.Type.systemBars())
        }
    }

    private fun leaveScreen(s: SessionState) {
        val focus = currentFocus
        if (focus?.hasPointerCapture() == true) {
            if (focus is RemotePad) focus.suspendCapture() else focus.releasePointerCapture()
            return
        }
        if (s.terminal || s.phase == Phase.Connecting) {
            session.disconnect()
            return
        }
        if (isFinishing) return
        val now = SystemClock.elapsedRealtime()
        if (s.connected && now > backDeadline) {
            backDeadline = now + 2_000L
            backHint?.cancel()
            backHint = Toast.makeText(this, "再返回一次切到后台", Toast.LENGTH_SHORT).also { it.show() }
            return
        }
        input.release()
        session.setForeground(false)
        if (supportsPip) setPictureInPictureParams(pipParams(false))
        returnHome(SHOW_DEVICES)
    }

    private fun diagnose() {
        session.disconnect()
        returnHome(SHOW_DOCTOR)
    }

    /** 画面转到后台继续，传完按返回回到这里。 */
    private fun openFiles() {
        val target = session.state?.target ?: return
        startActivity((application as GgycApp).filesIntent(Device(target.device ?: return, target.name)))
    }

    private fun returnHome(action: String) {
        startActivity(Intent(this, MainActivity::class.java).setAction(action)
            .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP))
        finish()
    }

    private fun rotate() {
        input.release()
        session.landscape = resources.configuration.orientation == Configuration.ORIENTATION_PORTRAIT
    }

    private fun pipParams(playing: Boolean) = PictureInPictureParams.Builder().apply {
        setAspectRatio(Rational(16, 9))
        videoRect?.takeUnless { it.isEmpty }?.let { setSourceRectHint(it) }
        if (Build.VERSION.SDK_INT >= 31) setAutoEnterEnabled(playing)
    }.build()

    private fun showPip() {
        if (!supportsPip) {
            toast("当前设备不支持画中画")
            return
        }
        input.release()
        session.setForeground(false)
        val params = pipParams(session.state?.connected == true)
        if (!runCatching { enterPictureInPictureMode(params) }.getOrDefault(false)) {
            session.setForeground(true)
            toast("未能进入画中画，请检查系统权限")
        }
    }

    override fun onPictureInPictureModeChanged(isInPictureInPictureMode: Boolean, newConfig: Configuration) {
        super.onPictureInPictureModeChanged(isInPictureInPictureMode, newConfig)
        pip = isInPictureInPictureMode
        if (!::input.isInitialized) return
        input.release()
        session.setForeground(!pip && hasWindowFocus())
    }

    override fun onResume() {
        super.onResume()
        if (::input.isInitialized) session.setForeground(!isInPictureInPictureMode)
    }

    override fun onUserLeaveHint() {
        bars().hide(WindowInsetsCompat.Type.ime())
        super.onUserLeaveHint()
    }

    override fun onPause() {
        backDeadline = 0L
        backHint?.cancel()
        backHint = null
        if (::input.isInitialized) {
            input.release()
            session.setForeground(false)
        }
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!::input.isInitialized) return
        if (!hasFocus) input.release()
        session.setForeground(hasFocus && !pip)
        if (hasFocus && session.state?.connected == true) immersive()
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean =
        remoteKey(event) || super.onKeyDown(keyCode, event)

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean =
        remoteKey(event) || super.onKeyUp(keyCode, event)

    private fun remoteKey(event: KeyEvent): Boolean {
        val s = session.state
        if (!::input.isInitialized || s?.connected != true || s.mode == ControlMode.Watch || pip) {
            return false
        }
        val down = event.action == KeyEvent.ACTION_DOWN
        val code = event.keyCode
        if (code == KeyEvent.KEYCODE_VOLUME_UP || code == KeyEvent.KEYCODE_VOLUME_DOWN) {
            val up = code == KeyEvent.KEYCODE_VOLUME_UP
            when (session.settings.volume) {
                VolumeKeys.Local -> return false
                VolumeKeys.Wheel -> if (down) input.scroll(0f, if (up) 120f else -120f)
                VolumeKeys.Page -> input.key(if (up) 75 else 78, down)
            }
            return true
        }
        if (currentFocus is DraftEditor) return false
        if (event.deviceId >= 0 && session.settings.hardwareInput) {
            Hid.android(code)?.let {
                input.key(it, down)
                return true
            }
        }
        return false
    }
}
