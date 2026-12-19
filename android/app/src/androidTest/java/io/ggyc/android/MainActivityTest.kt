package io.ggyc.android

import android.content.pm.PackageManager
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/** 所有测试都能在空白模拟器执行。既不改动已有信任记录，也不发起真实桌面连接。 */
@RunWith(AndroidJUnit4::class)
class MainActivityTest {
    @get:Rule val compose = createAndroidComposeRule<MainActivity>()

    private fun waitForHome() {
        compose.waitUntil(15_000) {
            compose.onAllNodesWithText("配对").fetchSemanticsNodes().isNotEmpty()
        }
    }

    @Test fun nativeIdentityIsAvailableAndControllerHasNoCapturePermissions() {
        waitForHome()
        val context = compose.activity
        val info = JSONObject(Native.call(obj("op" to "info").toString()))
        assertEquals(64, info.getString("id").length)
        assertTrue(info.has("devices"))
        @Suppress("DEPRECATION")
        val manifest = context.packageManager.getPackageInfo(context.packageName,
            PackageManager.GET_PERMISSIONS or PackageManager.GET_SERVICES)
        val permissions = manifest.requestedPermissions.orEmpty().toSet()
        assertTrue("android.permission.INTERNET" in permissions)
        assertFalse("android.permission.FOREGROUND_SERVICE_MEDIA_PROJECTION" in permissions)
        assertFalse("android.permission.RECORD_AUDIO" in permissions)
        assertFalse("android.permission.CAMERA" in permissions)
        assertFalse(manifest.services.orEmpty().any { it.permission == "android.permission.BIND_ACCESSIBILITY_SERVICE" })
        assertTrue(VideoDecoder.supported.contains("h264"))
    }

    @Test fun gestureTogglesPersistIndependently() {
        waitForHome()
        val prefs = Preferences(compose.activity)
        val initial = prefs.settings()
        compose.onNodeWithText("设置").performClick()
        fun toggle(title: String) {
            compose.onNodeWithText(title).performScrollTo().performClick()
            compose.waitForIdle()
        }
        try {
            toggle("双指缩放")
            val zoomChanged = initial.copy(pinchZoom = !initial.pinchZoom)
            assertEquals(zoomChanged, prefs.settings())
            toggle("虚拟按键振动反馈")
            assertEquals(zoomChanged.copy(keyHaptics = !initial.keyHaptics), prefs.settings())
            toggle("双指缩放")
            assertEquals(initial.copy(keyHaptics = !initial.keyHaptics), prefs.settings())
            toggle("虚拟按键振动反馈")
            assertEquals(initial, prefs.settings())
        } finally {
            prefs.save(initial)
        }
    }

    @Test fun tabsAndInvalidManualAddressAreHandled() {
        waitForHome()
        compose.onNodeWithText("设置").performClick()
        compose.onNodeWithText("操控与手势").assertExists()
        compose.onNodeWithText("诊断").performClick()
        compose.onNodeWithText("本机设备 ID").assertExists()
        compose.onNodeWithText("连接").performClick()
        compose.onNodeWithText("手动输入 IP").performScrollTo().performClick()
        compose.onNode(hasSetTextAction()).performScrollTo().performTextInput("invalid-address")
        compose.onNodeWithText("仅观看").performScrollTo().assertIsEnabled()
        // 直接验证和界面相同的 JNI 任务。无效地址在创建 socket 前就会失败。
        val id = -101L
        val task = obj("kind" to "connect", "name" to "Test", "control" to false,
            "preset" to Preset().toJson(), "codecs" to org.json.JSONArray(listOf("h264")),
            "target" to Target("Test", addr = "invalid-address").toJson())
        try {
            val result = JSONObject(Native.call(obj("op" to "start", "id" to id, "task" to task).toString()))
            assertFalse(result.toString(), result.has("error"))
            var error = JSONObject()
            for (i in 1..12) {
                error = JSONObject(Native.next(id))
                if (error.text("kind") == "error") break
            }
            assertTrue(error.text("message").contains("IP"))
        } finally {
            Bridge.close(id)
        }
        compose.onNodeWithText("设备").performClick()
        compose.onNodeWithText("配对").assertExists()
    }

    @Test fun invalidPasteCannotResubmitPreviousCode() {
        waitForHome()
        compose.onNodeWithText("连接").performClick()
        compose.onNodeWithText("临时连接").performClick()
        val field = compose.onNode(hasSetTextAction())
        val action = compose.onNodeWithText("发起临时连接")
        action.assertIsNotEnabled()
        field.performTextReplacement("abcd-12oi")
        action.assertIsEnabled()
        field.performTextReplacement("1234-56789")
        action.assertIsNotEnabled()
        compose.onNodeWithText("请输入有效的 8 位短码").assertExists()
        field.performTextClearance()
        action.assertIsNotEnabled()
    }
}
