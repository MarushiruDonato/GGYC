package io.ggyc.android

import android.app.Instrumentation
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.net.Uri
import android.os.Build
import android.os.ParcelFileDescriptor
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.test.*
import androidx.core.content.IntentCompat
import androidx.core.content.edit
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.junit4.createEmptyComposeRule
import androidx.lifecycle.Lifecycle
import androidx.test.core.app.ActivityScenario
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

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
        prepareStorage()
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

    /** 手机横过来又宽又矮，文件列表要占住大部分高度。 */
    @Test fun phoneHeldSidewaysStillShowsFilesAndTheirActions() {
        assumeTrue("平板横放时不用紧凑布局", app.resources.configuration.smallestScreenWidthDp < 600)
        prepareStorage()
        val root = File(Storage.downloads, "ggyc-test-${System.nanoTime()}")
        try {
            root.mkdirs()
            repeat(12) { File(root, "文件${'a' + it}.txt").writeText("$it") }
            ActivityScenario.launch<FilesActivity>(app.filesIntent(Device("0".repeat(64), "测试电脑"))).use { scenario ->
                val files = app.files
                compose.waitUntil(15_000) { files.local.path != null }
                compose.runOnIdle { files.go(Side.Local, root.path) }
                scenario.onActivity { it.requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_LANDSCAPE }
                waitFor("队列")
                waitFor("文件a.txt")
                fun visible() = ('a'..'l').count { compose.onAllNodesWithText("文件$it.txt").fetchSemanticsNodes()
                    .any { node -> node.boundsInRoot.height > 0 } && runCatching { compose.onNodeWithText("文件$it.txt").assertIsDisplayed() }.isSuccess }
                compose.waitUntil(5_000) { visible() >= 4 }

                // 勾选后操作替换工具栏，最多少看到一行
                val before = visible()
                compose.onNodeWithContentDescription("选择 文件a.txt").performClick()
                compose.onNodeWithText("已选 1 项 · 1 B").assertIsDisplayed()
                compose.onNodeWithText("发送").assertIsDisplayed()
                assertTrue(visible() >= before - 1)
                compose.onNodeWithText("取消").performClick()

                hold("文件c.txt")
                compose.onNodeWithText("重命名").assertIsDisplayed()
                compose.runOnIdle { files.local.menu = null }
                compose.onNodeWithContentDescription("本机的更多操作").performClick()
                compose.onNodeWithText("相册选图/视频").assertIsDisplayed()
                compose.onNodeWithText("按大小排序").performScrollTo().performClick()
                compose.runOnIdle { assertEquals(SortKey.Size, files.local.sort.key); files.local.sort = Sort() }

                compose.onNodeWithText("队列").performClick()
                compose.onNodeWithText("清除完结").assertIsDisplayed()
                compose.runOnIdle { files.expanded = false }
            }
        } finally {
            root.deleteRecursively()
        }
    }

    /** 只核对交给系统的内容，不真的打开别的应用。 */
    @Test fun phoneFilesCanBeOpenedAndShared() {
        prepareStorage()
        val root = File(Storage.downloads, "ggyc-test-${System.nanoTime()}")
        val sent = LinkedBlockingQueue<Intent>()
        val monitor = object : Instrumentation.ActivityMonitor() {
            override fun onStartActivity(intent: Intent): Instrumentation.ActivityResult? {
                if (intent.action != Intent.ACTION_VIEW && intent.action != Intent.ACTION_CHOOSER) return null
                sent += intent
                return Instrumentation.ActivityResult(0, null)
            }
        }
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        fun read(uri: Uri) = app.contentResolver.openInputStream(uri)!!.use { it.readBytes().decodeToString() }
        fun next() = checkNotNull(sent.poll(5, TimeUnit.SECONDS)) { "没有交给系统" }
        try {
            File(root, "相册").mkdirs()
            File(root, "合影 1.JPG").writeText("图")
            File(root, "说明.txt").writeText("文")
            ActivityScenario.launch<FilesActivity>(app.filesIntent(Device("0".repeat(64), "测试电脑"))).use {
                val files = app.files
                compose.waitUntil(15_000) { files.local.path != null }
                compose.runOnIdle { files.side = Side.Local; files.go(Side.Local, root.path) }
                waitFor("说明.txt")
                instrumentation.addMonitor(monitor)

                hold("合影 1.JPG")
                compose.onNodeWithText("用默认应用打开").performClick()
                val view = next()
                assertEquals("image/jpeg", view.type)
                assertEquals("图", read(view.data!!))
                val both = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
                assertEquals("能打开，也能存回去", both, view.flags and both)
                val apart = Intent.FLAG_ACTIVITY_NEW_DOCUMENT or Intent.FLAG_ACTIVITY_MULTIPLE_TASK
                assertEquals("不压在文件页上面，也不切回上次的旧内容", apart, view.flags and apart)
                // 在那边改完回来，列表要跟着变
                File(root, "合影 1.JPG").writeText("改过的图")
                it.moveToState(Lifecycle.State.CREATED).moveToState(Lifecycle.State.RESUMED)
                compose.waitUntil(5_000) { files.local.folder.items.any { item -> item.name == "合影 1.JPG" && item.size == 12L } }

                hold("说明.txt")
                compose.onNodeWithText("分享").performClick()
                val chooser = next()
                assertTrue(chooser.flags and Intent.FLAG_GRANT_READ_URI_PERMISSION != 0 && chooser.clipData != null)
                val one = IntentCompat.getParcelableExtra(chooser, Intent.EXTRA_INTENT, Intent::class.java)!!
                assertTrue(one.flags and Intent.FLAG_GRANT_READ_URI_PERMISSION != 0)
                assertEquals(Intent.ACTION_SEND to "text/plain", one.action to one.type)
                assertEquals("文", read(IntentCompat.getParcelableExtra(one, Intent.EXTRA_STREAM, Uri::class.java)!!))

                compose.onNodeWithContentDescription("选择 合影 1.JPG").performClick()
                compose.onNodeWithContentDescription("选择 说明.txt").performClick()
                hold("说明.txt")
                compose.onNodeWithText("用默认应用打开").assertDoesNotExist()
                compose.onNodeWithText("分享 (2)").performClick()
                val two = IntentCompat.getParcelableExtra(next(), Intent.EXTRA_INTENT, Intent::class.java)!!
                assertEquals(Intent.ACTION_SEND_MULTIPLE to "*/*", two.action to two.type)
                assertEquals(2, two.clipData!!.itemCount)

                // 文件夹不能打开或分享，和文件一起选中时也不行
                hold("相册")
                compose.onNodeWithText("复制").assertIsDisplayed()
                compose.onAllNodesWithText("分享", substring = true).assertCountEquals(0)
                compose.runOnIdle { files.local.menu = null }
                compose.onNodeWithContentDescription("选择 相册").performClick()
                hold("说明.txt")
                compose.onNodeWithText("分享 (3)").assertIsNotEnabled()
                compose.runOnIdle { files.local.menu = null; files.local.selected = emptySet() }

                // 列出来以后又没了的，只提示
                File(root, "说明.txt").delete()
                hold("说明.txt")
                compose.onNodeWithText("用默认应用打开").performClick()
                waitFor("找不到“说明.txt”，可能已被移动或删除")
                assertTrue(sent.isEmpty())
            }
        } finally {
            instrumentation.removeMonitor(monitor)
            root.deleteRecursively()
        }
    }

    @Test fun fileTypesFallBackToSomethingAppsAccept() {
        assertEquals("application/pdf", Storage.mime("合同.PDF"))
        assertEquals("application/vnd.android.package-archive", Storage.mime("a.apk"))
        assertEquals("text/plain", Storage.mime("运行.log").let { if (it.startsWith("text/")) "text/plain" else it })
        listOf("没有扩展名", "x.ggyc未知", ".").forEach { assertEquals("*/*", Storage.mime(it)) }
    }

    private fun prepareStorage() {
        // 通知授权的弹窗会挡住页面
        app.getSharedPreferences("ggyc", Context.MODE_PRIVATE).edit(commit = true) { putBoolean("askedNotifications", true) }
        if (Build.VERSION.SDK_INT < 30) listOf("READ", "WRITE").forEach {
            val grant = "pm grant ${app.packageName} android.permission.${it}_EXTERNAL_STORAGE"
            val output = InstrumentationRegistry.getInstrumentation().uiAutomation.executeShellCommand(grant)
            ParcelFileDescriptor.AutoCloseInputStream(output).use { stream -> stream.readBytes() }
        }
    }

    private fun hold(text: String) {
        compose.onNodeWithText(text).performTouchInput { longClick() }
    }

    private fun waitFor(text: String) =
        compose.waitUntil(10_000) { compose.onAllNodesWithText(text).fetchSemanticsNodes().isNotEmpty() }
}
