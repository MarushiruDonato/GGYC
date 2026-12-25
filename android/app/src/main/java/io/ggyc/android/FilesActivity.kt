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
    }
}

/** 需要系统界面配合的操作。 */
internal class Pickers(val media: () -> Unit, val documents: () -> Unit, val access: () -> Unit)
