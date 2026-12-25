package io.ggyc.android

import android.content.Context
import android.os.Build
import android.os.ParcelFileDescriptor
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.test.*
import androidx.core.content.edit
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.junit4.createEmptyComposeRule
import androidx.test.core.app.ActivityScenario
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File

private val app get() = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as GgycApp

@RunWith(AndroidJUnit4::class)
class FilesToolbarTest {
    @get:Rule val compose = createAndroidComposeRule<MainActivity>()

    @Test fun toolbarOffersFilesOnlyWhenTheComputerSupportsThem() {
        var opened = 0
        var state by mutableStateOf(SessionState(Target("测试电脑"), Preset(), ControlMode.Watch, Phase.Playing))
        val activity = compose.activity
        compose.runOnUiThread {
            activity.setContentView(ComposeView(activity).apply {
                setContent {
                    GgycTheme(dark = true) {
                        SessionOverlay(app.session, InputRouter({ _, _, _ -> true }, 1f), state, Panel.Toolbar, {}, {}, {}, { opened++ }, portrait = true)
                    }
                }
            })
        }
        compose.onNodeWithContentDescription("文件传输").assertDoesNotExist()
        compose.runOnUiThread { state = state.copy(files = true) }
        compose.onNodeWithContentDescription("文件传输").performScrollTo().performClick()
        compose.runOnIdle { assertEquals(1, opened) }
    }
}

/** 不连接任何电脑：用没有配对过的设备打开页面。 */
@RunWith(AndroidJUnit4::class)
class FilesActivityTest {
    @get:Rule val compose = createEmptyComposeRule()

    @Test fun unpairedDeviceExplainsItselfAndClosesCleanly() {
        // 通知授权的弹窗会挡住页面
        app.getSharedPreferences("ggyc", Context.MODE_PRIVATE).edit(commit = true) { putBoolean("askedNotifications", true) }
        val intent = app.filesIntent(Device("0".repeat(64), "测试电脑"))
        ActivityScenario.launch<FilesActivity>(intent).use { scenario ->
            compose.waitUntil(15_000) { compose.onAllNodesWithText("重新连接").fetchSemanticsNodes().isNotEmpty() }
            assertTrue(app.files.link is FileLink.Lost)
            // 重建页面时接着用原来的状态
            val files = app.files
            scenario.recreate()
            compose.waitUntil(15_000) { compose.onAllNodesWithText("重新连接").fetchSemanticsNodes().isNotEmpty() }
            assertNotNull(files.device)
        }
        compose.waitUntil(5_000) { app.files.device == null }
    }

    /** 本机一侧不需要连上电脑。文件都放在下载目录里新建的文件夹中。 */
    @Test fun phoneFilesCanBeCopiedRenamedAndDeleted() {
        app.getSharedPreferences("ggyc", Context.MODE_PRIVATE).edit(commit = true) { putBoolean("askedNotifications", true) }
        if (Build.VERSION.SDK_INT < 30) listOf("READ", "WRITE").forEach {
            val grant = "pm grant ${app.packageName} android.permission.${it}_EXTERNAL_STORAGE"
            val output = InstrumentationRegistry.getInstrumentation().uiAutomation.executeShellCommand(grant)
            ParcelFileDescriptor.AutoCloseInputStream(output).use { stream -> stream.readBytes() }
        }
        val root = File(Storage.downloads, "ggyc-test-${System.nanoTime()}")
        try {
            File(root, "相册").mkdirs()
            File(root, "相册/一.txt").writeText("1")
            File(root, "说明.txt").writeText("2")
            ActivityScenario.launch<FilesActivity>(app.filesIntent(Device("0".repeat(64), "测试电脑"))).use { scenario ->
                val files = app.files
                compose.waitUntil(15_000) { files.local.path != null }
                compose.runOnIdle { files.side = Side.Local; files.go(Side.Local, root.path) }
                waitFor("相册")

                // 文件夹也能勾选，粘贴到同一个文件夹得到副本
                compose.onNodeWithContentDescription("选择 相册").performClick()
                compose.onNodeWithText("发送").assertIsDisplayed()
                hold("相册")
                compose.onNodeWithText("复制").performClick()
                hold("共 2 项")
                compose.onNodeWithText("新建文件夹").assertIsDisplayed()
                compose.onNodeWithText("粘贴").performClick()
                waitFor("相册 - 副本")
                assertEquals("1", File(root, "相册 - 副本/一.txt").readText())
                compose.waitUntil(5_000) { files.work == null }
                assertTrue("复制后取消勾选", files.local.selected.isEmpty())

                hold("相册 - 副本")
                compose.onNodeWithText("重命名").performClick()
                compose.onNodeWithContentDescription("新名称").performTextReplacement("说明.txt")
                compose.onNodeWithText("确定").performClick()
                waitFor("已存在同名项目：说明.txt")
                compose.onNodeWithContentDescription("新名称").performTextReplacement("夏天")
                compose.onNodeWithText("确定").performClick()
                waitFor("夏天")
                assertTrue(File(root, "夏天/一.txt").exists() && !File(root, "相册 - 副本").exists())
                compose.waitUntil(5_000) { files.work == null }
                // 刚改名的那一项还高亮着，这时重建页面（如旋转屏幕）不能出错
                repeat(3) {
                    assertEquals("夏天", files.local.highlight)
                    scenario.recreate()
                    waitFor("夏天")
                }

                // 长按「发送」按钮也是弹出菜单，不会开始传
                hold("↑ 发送")
                compose.onNodeWithText("重命名").assertIsDisplayed()
                compose.runOnIdle { files.local.menu = null }

                // 粘贴到长按的文件夹里面
                hold("夏天")
                compose.onNodeWithText("粘贴到此文件夹").performClick()
                compose.waitUntil(5_000) { files.work == null && File(root, "夏天/相册/一.txt").exists() }

                // 先取消一次：什么也不能动
                compose.onNodeWithContentDescription("选择 夏天").performClick()
                compose.onNodeWithContentDescription("选择 说明.txt").performClick()
                hold("说明.txt")
                compose.onNodeWithText("重命名").assertIsNotEnabled()
                compose.onNodeWithText("删除 (2)").performClick()
                compose.onNodeWithText("确认删除这 2 个项目？").assertIsDisplayed()
                compose.onAllNodesWithText("取消").onLast().performClick()
                assertTrue(File(root, "夏天").exists() && File(root, "说明.txt").exists())
                hold("说明.txt")
                compose.onNodeWithText("删除 (2)").performClick()
                compose.onNodeWithText("确认删除").performClick()
                compose.waitUntil(5_000) { files.work == null && files.local.folder.items.size == 1 }
                assertEquals(listOf("相册"), root.list()!!.toList())

                // 系统的文件夹不给删
                compose.runOnIdle {
                    files.local.path = File(Storage.downloads).parent
                    files.askDelete(Side.Local, listOf(FileItem("Download", true)))
                    assertNull(files.ask)
                }
            }
        } finally {
            root.deleteRecursively()
        }
    }

    private fun hold(text: String) {
        compose.onNodeWithText(text).performTouchInput { longClick() }
    }

    private fun waitFor(text: String) =
        compose.waitUntil(10_000) { compose.onAllNodesWithText(text).fetchSemanticsNodes().isNotEmpty() }
}
