package io.ggyc.android

import android.graphics.Rect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.toPixelMap
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.createAndroidComposeRule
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

    /** [at] 周围最亮的一点有多亮。 */
    private fun brightness(at: Offset): Float {
        val pixels = compose.onRoot().captureToImage().toPixelMap()
        val x = at.x.toInt()
        val y = at.y.toInt()
        return (x - 4..x + 12).maxOf { i -> (y - 4..y + 12).maxOf { j -> pixels[i, j].red } }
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
