package io.ggyc.android

import android.Manifest
import android.content.ActivityNotFoundException
import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts.*
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import java.io.File

class FilesActivity : ComponentActivity() {
    private val files get() = (application as GgycApp).files
    private var leaving by mutableStateOf(false)
    private val notifications = registerForActivityResult(RequestPermission()) { }
    private val media = registerForActivityResult(PickMultipleVisualMedia()) { files.sendPicked(it) }
    private val documents = registerForActivityResult(OpenMultipleDocuments()) { files.sendPicked(it) }
    private val access = registerForActivityResult(RequestMultiplePermissions()) {
        files.storageChanged()
        // 拒绝两次后系统不再弹窗，只能去设置里开
        if (!files.canBrowse) files.say("没有存储权限。可以在系统设置的应用权限里打开")
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        if (!open(intent)) return finish()
        files.attach(this)
        askNotifications(notifications)
        val pickers = Pickers(
            media = { pick { media.launch(PickVisualMediaRequest(PickVisualMedia.ImageAndVideo)) } },
            documents = { pick { documents.launch(arrayOf("*/*")) } },
            access = ::requestAccess,
            open = ::openFile, share = ::shareFiles,
        )
        setContent {
            GgycTheme {
                FilesPage(files, pickers, ::leave)
                if (leaving) LeaveDialog(files.queue.unfinished, files.work, { leaving = false }, ::pauseAndLeave)
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        open(intent)
    }

    private fun open(intent: Intent): Boolean {
        val id = intent.getStringExtra(ID) ?: return false
        files.open(Device(id, intent.getStringExtra(NAME).orEmpty()))
        return true
    }

    override fun onStart() {
        super.onStart()
        files.show(true)
    }

    override fun onResume() {
        super.onResume()
        files.returned()
    }

    override fun onStop() {
        files.show(false)
        super.onStop()
    }

    override fun onDestroy() {
        if (isFinishing) files.detach(this)
        super.onDestroy()
    }

    private fun pick(launch: () -> Unit) = try {
        launch()
    } catch (_: ActivityNotFoundException) {
        files.say("这台设备没有可用的文件选择器")
    }

    private fun openFile(file: File) = hand(listOf(file), "打开") {
        try {
            startActivity(Storage.viewIntent(this, file))
        } catch (_: ActivityNotFoundException) {
            // 没有应用认这个类型，让用户从所有应用里挑
            startActivity(Storage.viewIntent(this, file, "*/*"))
        }
        files.opened = file
    }

    private fun shareFiles(list: List<File>) {
        if (list.size > MAX_SHARED) return files.say("一次最多分享 $MAX_SHARED 个文件")
        hand(list, "分享") { startActivity(Storage.shareIntent(this, list)) }
    }

    /** 把文件交给别的应用。 */
    private fun hand(list: List<File>, verb: String, act: () -> Unit) {
        val missing = list.firstOrNull { !it.isFile }
        if (missing != null) {
            files.refresh(Side.Local)
            return files.say("找不到“${missing.name}”，可能已被移动或删除")
        }
        try {
            act()
        } catch (_: ActivityNotFoundException) {
            files.say("没有可以${verb}这种文件的应用")
        } catch (_: RuntimeException) {
            files.say(if (list.size > 1) "无法分享这些文件，请分几次试试" else "无法${verb}这个文件")
        }
    }

    private fun requestAccess() {
        if (!Storage.settingsPage) {
            access.launch(arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE, Manifest.permission.WRITE_EXTERNAL_STORAGE))
            return
        }
        val opened = Storage.accessSettings(this).any { intent ->
            runCatching { startActivity(intent) }.isSuccess
        }
        if (!opened) files.say("请在系统设置里允许 GG远程 管理所有文件")
    }

    private fun leave() {
        if (files.busy) leaving = true else pauseAndLeave()
    }

    private fun pauseAndLeave() {
        files.close()
        // 从通知打开时下面没有别的页面
        if (isTaskRoot) startActivity(Intent(this, MainActivity::class.java))
        finish()
    }

    companion object {
        const val ID = "device"
        const val NAME = "name"
        /** 地址要整个传给系统，太多会超出上限。 */
        private const val MAX_SHARED = 200
    }
}

/** 需要系统界面配合的操作。 */
internal class Pickers(
    val media: () -> Unit, val documents: () -> Unit, val access: () -> Unit,
    val open: (File) -> Unit, val share: (List<File>) -> Unit,
)
