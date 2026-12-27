package io.ggyc.android

import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.test.ext.junit.runners.AndroidJUnit4
import java.io.ByteArrayInputStream
import java.io.File
import java.io.IOException
import java.security.MessageDigest
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/** 发布内容放在内存里，不访问网络，也不打开系统安装器。 */
@RunWith(AndroidJUnit4::class)
class UpdateFlowTest {
    @get:Rule val compose = createAndroidComposeRule<MainActivity>()
    private val app get() = compose.activity.application as GgycApp
    private val pages = mutableMapOf<String, ByteArray>()
    private var offline = false
    /** 每次读取前等多久，用来让下载停在半路。 */
    @Volatile private var wait = 0L
    private var cut = false
    private var real: Updates? = null
    private val release = Release(Version(9, 0, 0))
    private val api = "https://api.github.com/repos/MarushiruDonato/GGYC/releases?per_page=20"
    private lateinit var updates: Updates

    @Before fun ready() {
        clear()
        updates = create()
        compose.runOnUiThread { real = app.updates; app.updates = updates }
    }

    private fun create() = Updates(app, { url ->
            if (offline) throw IOException("没有网络")
            pages[url]?.let { UpdateSource.Response(slow(ByteArrayInputStream(it)), if (url == release.url && cut) it.size + 9L else it.size.toLong()) }
        }, Version(1, 0, 0))

    private fun slow(input: java.io.InputStream) = object : java.io.FilterInputStream(input) {
        override fun read(b: ByteArray, off: Int, len: Int): Int {
            Thread.sleep(wait)
            return super.read(b, off, len)
        }
    }

    @After fun clear() {
        real?.let { compose.runOnUiThread { updates.cancel(); app.updates = it } }
        app.prefs.updateChecked = 0
        app.prefs.updateSkipped = null
        app.prefs.updatePending = null
        File(app.cacheDir, "updates").deleteRecursively()
    }

    private fun publish(apk: ByteArray, hash: String = sha(apk)) {
        pages[api] = """[{"tag_name":"v9.0.0","assets":[{"name":"${release.name}","size":${apk.size}},{"name":"${release.name}.sha256"}]}]""".toByteArray()
        pages[release.url] = apk
        pages[release.checksum] = "$hash  ${release.name}\n".toByteArray()
    }

    private fun sha(bytes: ByteArray) = MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }

    private fun show(interrupts: String? = null) {
        val activity = compose.activity
        compose.runOnUiThread {
            activity.setContentView(ComposeView(activity).apply {
                setContent { GgycTheme { if (updates.showing) UpdateDialog(updates, interrupts) } }
            })
        }
    }

    private fun check(manual: Boolean) {
        compose.runOnUiThread { updates.check(manual) }
        compose.waitUntil(5_000) { updates.state != UpdateState.Checking }
    }

    @Test fun skippedVersionOnlyReturnsWhenAskedFor() {
        publish(byteArrayOf(1))
        show("正在进行的远程会话")
        check(manual = false)
        compose.onNodeWithText("发现新版本 9.0.0").assertIsDisplayed()
        compose.onNodeWithText("安装会中断正在进行的远程会话。").assertIsDisplayed()
        assertTrue(app.prefs.updateChecked > 0)
        compose.onNodeWithText("稍后").performClick()
        compose.onNodeWithText("发现新版本 9.0.0").assertDoesNotExist()

        check(manual = false)
        compose.onNodeWithText("跳过此版本").performClick()
        check(manual = false)
        compose.onNodeWithText("发现新版本 9.0.0").assertDoesNotExist()
        check(manual = true)
        compose.onNodeWithText("发现新版本 9.0.0").assertIsDisplayed()
    }

    @Test fun automaticFailureStaysQuietAndManualFailureExplains() {
        offline = true
        show()
        check(manual = false)
        assertEquals(UpdateState.Idle, updates.state)
        assertEquals(0L, app.prefs.updateChecked)
        check(manual = true)
        assertEquals(UpdateState.Failed("网络连接失败，请检查网络后重试"), updates.state)
        assertFalse(updates.showing)
    }

    @Test fun feedIsUsedWhenTheApiRefuses() {
        publish(byteArrayOf(1))
        pages.remove(api)
        // 9.1.0 只有电脑端安装包
        pages["$REPO/releases.atom"] = listOf("v9.1.0", "v9.0.0").joinToString("") { """<link href="$REPO/releases/tag/$it"/>""" }.toByteArray()
        check(manual = true)
        assertEquals(UpdateState.Available(release), updates.state)
    }

    @Test fun damagedOrForeignPackagesAreNeverOffered() {
        fun download(): String {
            compose.runOnUiThread { updates.download() }
            compose.waitUntil(20_000) { updates.state !is UpdateState.Downloading }
            return (updates.state as UpdateState.Broken).reason
        }
        show()
        publish(byteArrayOf(1, 2, 3), hash = "0".repeat(64))
        check(manual = true)
        assertTrue(download().contains("校验不通过"))
        compose.onNodeWithText("更新失败").assertIsDisplayed()
        compose.onNodeWithText("打开发布页").assertIsDisplayed()
        assertEquals(0, File(app.cacheDir, "updates").list().orEmpty().size)

        // 测试包本身是另一个应用
        val other = androidx.test.platform.app.InstrumentationRegistry.getInstrumentation().context.packageCodePath
        publish(File(other).readBytes())
        assertTrue(download().contains("不是 GG远程"))
    }

    @Suppress("DEPRECATION")
    private fun serving() = app.getSystemService(android.app.ActivityManager::class.java).getRunningServices(100)
        .any { it.service.className == UpdateService::class.java.name && it.foreground }

    @Test fun downloadHoldsAForegroundServiceUntilItEndsOrIsCancelled() {
        publish(File(app.packageCodePath).readBytes())
        check(manual = true)
        wait = 50
        compose.runOnUiThread { updates.hide(); updates.download() }
        compose.waitUntil(10_000) { serving() && updates.done > 0 }
        compose.runOnUiThread { updates.cancel() }
        assertTrue(updates.state is UpdateState.Available)
        compose.waitUntil(10_000) { !serving() }

        // 取消后马上重新下载，不受旧任务影响
        wait = 0
        compose.runOnUiThread { updates.download() }
        compose.waitUntil(60_000) { updates.state !is UpdateState.Downloading }
        assertTrue(updates.state.toString(), updates.state is UpdateState.Ready)
        compose.waitUntil(10_000) { !serving() }
    }

    /** 换一份新的状态，相当于应用被系统结束后重新打开主界面。 */
    private fun reopen(): Updates {
        val fresh = create()
        val screen = MainScope()
        try {
            compose.runOnUiThread { screen.launch { fresh.watch(UpdateEvery.Never) } }
            compose.waitForIdle()
            Thread.sleep(2_000)
        } finally { screen.cancel() }
        return fresh
    }

    @Test fun agreedUpdateContinuesAfterTheProcessDies() {
        publish(File(app.packageCodePath).readBytes())
        check(manual = true)
        compose.runOnUiThread { updates.download(); updates.hide() }
        compose.waitUntil(60_000) { updates.state !is UpdateState.Downloading }

        // 已经下载好的不用联网
        offline = true
        val ready = reopen()
        assertTrue(ready.state.toString(), ready.state is UpdateState.Ready)
        assertTrue(ready.showing)

        // 没下载完的重新询问
        offline = false
        File(app.cacheDir, "updates").deleteRecursively()
        val asked = reopen()
        assertTrue(asked.state.toString(), asked.state is UpdateState.Available)
        assertTrue(asked.showing)

        // 点过稍后就不再每次打开都问
        compose.runOnUiThread { asked.hide() }
        assertEquals(UpdateState.Idle, reopen().state)
    }

    @Test fun truncatedDownloadIsReported() {
        publish(byteArrayOf(1, 2, 3))
        cut = true
        check(manual = true)
        compose.runOnUiThread { updates.download() }
        compose.waitUntil(20_000) { updates.state !is UpdateState.Downloading }
        assertEquals("下载不完整，请重试", (updates.state as UpdateState.Broken).reason)
    }

    @Test fun manualRequestDuringAnAutomaticCheckIsHonoured() {
        offline = true
        compose.runOnUiThread { updates.check(manual = false); updates.check(manual = true) }
        compose.waitUntil(5_000) { updates.state != UpdateState.Checking }
        assertTrue(updates.state is UpdateState.Failed)
    }

    @Test fun verifiedPackageIsReadyAndNotDownloadedTwice() {
        publish(File(app.packageCodePath).readBytes())
        check(manual = true)
        // 弹窗收起后在后台下载，完成时再弹出来，不直接打开安装器
        compose.runOnUiThread { updates.hide(); updates.download() }
        compose.waitUntil(60_000) { updates.state !is UpdateState.Downloading }
        val ready = updates.state as? UpdateState.Ready ?: error(updates.state.toString())
        assertTrue(ready.file.exists())
        assertTrue(updates.showing)
        assertFalse(updates.launch)
        show()
        compose.onNodeWithText("安装").assertIsDisplayed()

        // 界面撤掉，下面不会真的打开系统安装器
        compose.runOnUiThread { compose.activity.setContentView(android.view.View(compose.activity)) }
        pages.remove(release.url)
        compose.runOnUiThread { updates.check(manual = true) }
        compose.waitUntil(5_000) { updates.state is UpdateState.Available }
        compose.runOnUiThread { updates.download() }
        compose.waitUntil(60_000) { updates.state !is UpdateState.Downloading }
        assertEquals(ready, updates.state)
        // 弹窗开着时下载完，直接交给系统安装器
        assertTrue(updates.launch)
    }
}
