package io.ggyc.android

import android.graphics.Rect
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.toPixelMap
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.text.TextLayoutResult
import androidx.compose.ui.unit.Density
import androidx.core.view.children
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.After
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/** 只显示会话界面，不连接任何电脑。画面一直是黑的。 */
@RunWith(AndroidJUnit4::class)
class SessionScreenTest {
    @get:Rule val compose = createAndroidComposeRule<MainActivity>()
    private val input = InputRouter({ _, _, _ -> true }, 1f)
    private var state by mutableStateOf(
        SessionState(Target("测试电脑"), Preset(hud = HudStyle.Hidden), ControlMode.Direct, Phase.Playing),
    )

    private var video = Rect()
    private val session get() = (compose.activity.application as GgycApp).session

    @After fun close() = compose.runOnUiThread { session.disconnect() }

    private fun show() {
        val activity = compose.activity
        compose.runOnUiThread {
            // 地址无效，不会真的去连。只为有一份会话设置。
            session.start(Target("测试", addr = "invalid-address"), Preset(), Settings("测试"), false, null)
            activity.setContentView(ComposeView(activity).apply {
                setContent {
                    GgycTheme(dark = true) {
                        SessionScreen(session, state, input, false, {}, {}, {}, {}, { video = it })
                    }
                }
            })
        }
        compose.waitForIdle()
    }

    /** [at] 周围最亮的一点有多亮。视频在窗口下面，窗口截图里那里是透明的，当作黑色。 */
    private fun brightness(at: Offset): Float {
        val pixels = compose.onRoot().captureToImage().toPixelMap()
        val x = at.x.toInt()
        val y = at.y.toInt()
        return (x - 4..x + 12).maxOf { i -> (y - 4..y + 12).maxOf { j -> pixels[i, j].run { red * alpha } } }
    }

    private fun cursor() = with(input.view) { Offset(video.left + left + input.x * width, video.top + top + input.y * height) }

    @Test fun qualityPanelStaysOpenWhileThePictureIsRebuilt() {
        show()
        compose.onNodeWithContentDescription("会话工具栏").performClick()
        compose.onNodeWithContentDescription("画质").performScrollTo().performClick()
        compose.onNodeWithText("释放全部按键").performScrollTo().assertIsDisplayed()

        // 改分辨率后电脑会重建画面
        compose.runOnIdle { state = state.copy(phase = Phase.Recovering, message = "正在切换画面，已暂停控制") }
        compose.onNodeWithText("正在切换画面，已暂停控制").assertIsDisplayed()
        compose.onNodeWithText("释放全部按键").assertIsDisplayed()
        compose.runOnIdle { state = state.copy(phase = Phase.Playing) }
        compose.onNodeWithText("释放全部按键").assertIsDisplayed()

        compose.onNodeWithContentDescription("收起画质").performScrollTo().performClick()
        compose.onNodeWithText("画质与会话控制").assertDoesNotExist()
    }

    /** 画面、光标和触摸用同一套坐标，视频必须正好落在算出来的位置。 */
    @Test fun videoFollowsZoomAndPan() {
        show()
        fun find(view: View): SurfaceView? = view as? SurfaceView
            ?: (view as? ViewGroup)?.children?.firstNotNullOfOrNull(::find)
        for (mode in ScaleMode.entries) {
            compose.runOnIdle { input.view = input.view.copy(mode = mode, zoom = 2f, panX = 40f, panY = -25f) }
            compose.runOnIdle {
                val surface = checkNotNull(find(compose.activity.window.decorView))
                val corners = floatArrayOf(0f, 0f, surface.width.toFloat(), surface.height.toFloat())
                surface.matrix.mapPoints(corners)
                val v = input.view
                assertArrayEquals("$mode", floatArrayOf(v.left, v.top, v.left + v.width, v.top + v.height), corners, 1f)
            }
        }
    }

    @Test fun badgeSaysWhenTheNetworkIsSimulated() {
        fun hud(sim: String?, limit: Int?) = obj("rtt" to 61.0, "finalLoss" to 0.0, "sim" to sim, "limit" to limit)
        state = state.copy(hud = hud(null, null), preset = Preset(hud = HudStyle.Compact))
        show()
        compose.onNodeWithText("模拟", substring = true).assertDoesNotExist()
        compose.runOnIdle { state = state.copy(hud = hud(null, 20_000)) }
        compose.onNodeWithText("模拟 · ", substring = true).assertIsDisplayed()
        compose.runOnIdle { state = state.copy(hud = hud("手机网络", 20_000), preset = Preset(hud = HudStyle.Detail)) }
        compose.onNodeWithText("手机网络 · 限 20 Mbps").assertIsDisplayed()
        compose.onNodeWithText("模拟").assertIsDisplayed()
    }

    /** 系统字体调大、数字都很长时，详细角标里每个字都要显示全。 */
    @Test fun detailedBadgeIsNeverCutOff() {
        val data = obj(
            "rtt" to 312.4, "finalLoss" to 10.25, "loss" to 12.75, "time" to 36_125, "endToEnd" to 512.3,
            "capture" to 10.1, "encode" to 17.4, "decode" to 12.2, "rx" to 148.6, "fps" to 144.0,
            "sim" to "300 ms 10%", "limit" to 50_000,
        )
        state = state.copy(hud = data, preset = Preset(hud = HudStyle.Detail), route = "局域网")
        var scale by mutableStateOf(1f)
        val activity = compose.activity
        compose.runOnUiThread {
            activity.setContentView(ComposeView(activity).apply {
                setContent {
                    GgycTheme(dark = true) {
                        CompositionLocalProvider(LocalDensity provides Density(LocalDensity.current.density, scale)) {
                            Hud(state, session) {}
                        }
                    }
                }
            })
        }
        for (size in listOf(0.85f, 1f, 1.15f, 1.3f, 1.8f)) {
            compose.runOnIdle { scale = size }
            for (text in listOf("时长 10:02:05", "RTT 312.4 ms", "模拟", "300 ms 10% · 限 50 Mbps", "10.1/17.4/12.2 ms",
                "148.6 Mbps/144 fps", "丢包/补发后", "12.75%/10.25%")) {
                val layout = mutableListOf<TextLayoutResult>()
                compose.onNodeWithText(text).performSemanticsAction(SemanticsActions.GetTextLayoutResult) { it(layout) }
                assertFalse("字体 $size 倍时“$text”显示不全", layout.single().isLineEllipsized(0))
            }
        }
    }

    /** 选项来自原生端，点了以后留到下一次连接。 */
    @Test fun simulatedNetworkIsPickedInTheQualityPanel() {
        show()
        try {
            compose.onNodeWithContentDescription("会话工具栏").performClick()
            compose.onNodeWithContentDescription("画质").performScrollTo().performClick()
            compose.onNodeWithText("模拟网络（测试）").performScrollTo().performClick()
            compose.onNodeWithText("拥挤 Wi-Fi").performScrollTo().performClick()
            compose.onNodeWithText("先排队").assertDoesNotExist()
            compose.onNodeWithText("3").performScrollTo().performClick()
            compose.onNodeWithText("先排队").performScrollTo().performClick()
            compose.runOnIdle { assertEquals(NetworkSim(2, 20, 20, 3000, true), session.networkSim) }
            compose.onNodeWithText("拥挤 Wi-Fi · 限 3 Mbps").performScrollTo().assertIsDisplayed()
            compose.onNodeWithText("100 ms").performScrollTo().performClick()
            compose.runOnIdle { assertEquals("改了延迟就不再是现成的网络", NetworkSim(0, 100, 20, 3000, true), session.networkSim) }
        } finally {
            compose.runOnIdle { session.simulate(NetworkSim()) }
        }
    }

    @Test fun directModeShowsTheTouchInsteadOfTheCursor() {
        state = state.copy(mode = ControlMode.Pad)
        show()
        assertTrue("触控板模式照常画光标", brightness(cursor()) > .9f)
        compose.runOnIdle { state = state.copy(mode = ControlMode.Direct) }
        assertTrue("直触不画光标", brightness(cursor()) < .1f)

        val finger = cursor() + Offset(60f, 40f)
        compose.onRoot().performTouchInput { down(finger) }
        Thread.sleep(200)
        assertTrue("手指下有圆片", brightness(finger) in .3f..0.8f)
        compose.onRoot().performTouchInput { up() }
        Thread.sleep(600)
        assertTrue("松手后圆片消失", brightness(finger) < .1f)
        assertTrue("点过以后仍不画光标", brightness(cursor()) < .1f)
        compose.runOnIdle { input.pointing = true }
        assertTrue("用外接鼠标时画光标", brightness(cursor()) > .9f)
    }
}
