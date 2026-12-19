package io.ggyc.android

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.width
import androidx.compose.runtime.mutableStateOf
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.unit.dp
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class SessionCardTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    @Test fun oneTapDisconnectOnANarrowScreenNeverOpensTheSession() {
        val state = SessionState(
            Target("工作室 · Windows 电脑 · 这是一台名称很长的设备"), Preset(), ControlMode.Pad,
            phase = Phase.Recovering, route = "局域网",
            hud = obj("label" to "1080p 60 fps · 标准 · HEVC", "time" to 315, "rx" to 2.34),
        )
        val visible = mutableStateOf(true)
        var returns = 0
        var disconnects = 0
        val activity = ui.activity
        ui.runOnUiThread {
            activity.setContentView(ComposeView(activity).apply {
                setContent {
                    GgycTheme(dark = false) {
                        Box(Modifier.width(264.dp)) {
                            if (visible.value) SessionCard(state, background = true, resume = { returns++ }) {
                                disconnects++
                                visible.value = false
                            }
                        }
                    }
                }
            })
        }
        ui.onNodeWithText("后台会话").assertIsDisplayed()
        ui.onNodeWithText("局域网 · 视频接收 2.34 Mbps · 5:15").assertIsDisplayed()
        ui.onNodeWithText("返回会话").assertIsDisplayed().assertHeightIsAtLeast(48.dp)
        ui.onNodeWithText("断开连接").assertIsDisplayed().assertHeightIsAtLeast(48.dp).performTouchInput { click() }
        ui.onNodeWithText("后台会话").assertDoesNotExist()
        ui.runOnIdle {
            assertEquals(0, returns)
            assertEquals(1, disconnects)
        }
    }
}
