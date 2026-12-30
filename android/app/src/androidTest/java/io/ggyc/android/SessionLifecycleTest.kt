package io.ggyc.android

import android.app.ActivityManager
import android.content.Intent
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.ViewModelProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/** 使用无效地址和 ID 验证真实服务与 JNI 生命周期，地址校验在网络请求前失败。 */
@RunWith(AndroidJUnit4::class)
class SessionLifecycleTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()
    private lateinit var app: GgycApp
    private lateinit var model: MainModel
    private val target = Target("测试", addr = "invalid-address")

    @Before fun ready() {
        ui.waitUntil(15_000) { ui.onAllNodesWithText("配对").fetchSemanticsNodes().isNotEmpty() }
        ui.runOnIdle {
            app = ui.activity.application as GgycApp
            model = ViewModelProvider(ui.activity)[MainModel::class.java]
            assertNull(app.session.state)
        }
    }

    @Suppress("DEPRECATION")
    private fun waitForServiceToStop() {
        val manager = app.getSystemService(ActivityManager::class.java)
        ui.waitUntil(10_000) {
            manager.getRunningServices(100).none { it.service.className == SessionService::class.java.name }
        }
    }

    @Test fun fastCancellationStaleStartAndFailureAllRetireTheForegroundService() {
        val session = app.session
        try {
            ui.runOnIdle {
                repeat(3) {
                    session.start(target, Preset(), model.settings, false, null)
                    session.disconnect()
                }
                app.startForegroundService(Intent(app, SessionService::class.java)
                    .putExtra(SessionService.GENERATION, session.serviceGeneration - 1))
            }
            waitForServiceToStop()
            ui.runOnIdle { session.start(target, Preset(), model.settings, false, null) }
            ui.waitUntil(10_000) { session.state?.terminal == true }
            waitForServiceToStop()
            ui.runOnIdle {
                val state = requireNotNull(session.state)
                assertEquals(Phase.Failed, state.phase)
                assertTrue(state.message, state.message.contains("IP"))
            }
        } finally {
            ui.runOnIdle { session.disconnect() }
        }
    }

    /** 模拟网络只管一次会话。没有会话时选的留给下一次。 */
    @Test fun simulatedNetworkIsForgottenWhenTheSessionEnds() {
        val session = app.session
        val slow = NetworkSim(delay = 200, loss = 10)
        try {
            ui.runOnIdle {
                session.simulate(slow)
                session.start(target, Preset(), model.settings, false, null)
                assertEquals("连接前选的要用在这一次", slow, session.networkSim)
                session.disconnect()
                assertEquals(NetworkSim(), session.networkSim)
                session.start(target, Preset(), model.settings, false, null)
                session.simulate(slow)
            }
            ui.waitUntil(10_000) { session.state?.terminal == true }
            ui.runOnIdle {
                assertEquals("连接失败也算结束", NetworkSim(), session.networkSim)
                session.simulate(slow)
                session.disconnect()
                assertEquals("失败以后才选的留给下一次", slow, session.networkSim)
            }
        } finally {
            ui.runOnIdle {
                session.disconnect()
                session.simulate(NetworkSim())
            }
        }
    }

    @Test fun currentInputPreferencesChangeWithoutReplacingTheSessionPresetOrDirection() {
        ui.runOnIdle {
            val session = app.session
            val initial = Settings("测试", scale = ScaleMode.Native)
            val changes = initial.copy(
                sensitivity = 2.5f, hardwareInput = false, volume = VolumeKeys.Page, stayAwake = false,
                natural = false, pinchZoom = false, keyHaptics = false, vibrate = false,
            )
            try {
                session.start(target, Preset(), initial, false, null)
                assertTrue(session.landscape)
                session.landscape = false
                session.router.view = session.router.view.copy(zoom = 2f, panX = 60f, panY = 15f)
                session.updateGestures(changes.copy(scale = ScaleMode.Fill, preset = Preset(fps = 30)))
                assertEquals(changes, session.settings)
                assertEquals(2.5f, session.router.sensitivity)
                assertEquals(Viewport(mode = ScaleMode.Native), session.router.view)
                assertFalse(session.landscape)
            } finally {
                session.disconnect()
            }
        }
        waitForServiceToStop()
    }

    @Test fun stopAndDismissProbeAllowAnImmediateConnectionOnTheSameMainThreadTurn() {
        val task = obj("kind" to "connect", "name" to "Test", "target" to target.toJson(),
            "preset" to Preset().toJson(), "codecs" to JSONArray(listOf("h264")), "control" to false)
        ui.runOnIdle {
            repeat(8) { cycle ->
                model.startTest(Device("?", "测试"))
                // 无效 ID 可能在主线程发起取消前已被 Rust 拒绝。不能把这个合法的快速失败当成名额冲突。
                val probe = requireNotNull(model.probe)
                assertTrue(probe.text, probe.running || (probe.interrupted && "设备 ID 无效" in probe.text))
                if (cycle % 2 == 0) model.dismissTest() else model.stopTest()
                assertFalse(model.probe?.running == true)
                val id = -202L
                try {
                    val response = JSONObject(Native.call(obj("op" to "start", "id" to id, "task" to task).toString()))
                    assertFalse(response.toString(), response.has("error"))
                } finally {
                    Bridge.close(id)
                }
            }
        }
    }

    @Test fun idlePairEntrySurvivesLeavingTheApp() {
        ui.runOnIdle { model.showPair(local = false) }
        ui.onNode(hasSetTextAction()).performTextInput("ABCD")
        ui.activityRule.scenario.moveToState(Lifecycle.State.CREATED)
        ui.activityRule.scenario.moveToState(Lifecycle.State.RESUMED)
        ui.onNode(hasSetTextAction()).assertTextContains("ABCD", substring = true)
        ui.onNodeWithText("确认配对").assertIsNotEnabled()
        ui.runOnIdle { model.hidePair() }
    }
}
