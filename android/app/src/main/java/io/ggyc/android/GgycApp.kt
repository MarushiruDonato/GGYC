package io.ggyc.android

import android.Manifest
import android.app.Activity
import android.app.Application
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.PersistableBundle
import android.widget.Toast
import androidx.activity.result.ActivityResultLauncher
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.edit

class GgycApp : Application() {
    internal val prefs by lazy { Preferences(this) }
    internal val session by lazy { SessionController(this) }
    internal val files by lazy { FilesController(this) }
    /** 测试时换成不访问网络的。 */
    internal lateinit var updates: Updates
    internal var networkGeneration by mutableIntStateOf(0)
        private set
    private var current: Network? = null
    private val log = ArrayDeque<String>()

    override fun onCreate() {
        super.onCreate()
        updates = Updates(this)
        val manager = getSystemService(ConnectivityManager::class.java)
        current = manager.activeNetwork
        manager.registerDefaultNetworkCallback(object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                if (current == network) return
                current = network
                networkGeneration++
                session.networkChanged()
            }

            override fun onLost(network: Network) {
                if (current != network) return
                current = null
                networkGeneration++
            }
        }, Handler(Looper.getMainLooper()))
    }

    internal fun networkLabel(): String {
        val manager = getSystemService(ConnectivityManager::class.java)
        val caps = manager.getNetworkCapabilities(manager.activeNetwork) ?: return "未联网"
        return when {
            caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "Wi-Fi"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "移动数据"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "以太网"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) -> "VPN"
            else -> "其他网络"
        }
    }

    // 仅记录本次进程的状态变化，不记录短码、设备标识、地址、按键或画面。
    internal fun record(event: String) {
        if (log.size >= 120) log.removeFirst()
        log.addLast("${android.text.format.DateFormat.format("HH:mm:ss", System.currentTimeMillis())}  $event")
    }

    internal fun exportLog(context: Context) {
        val text = buildString {
            appendLine("GG远程 ${BuildConfig.VERSION_NAME} · Android ${Build.VERSION.RELEASE} · ${networkLabel()}")
            appendLine("视频解码格式  ${VideoDecoder.supported.joinToString()}")
            log.forEach { appendLine(it) }
        }
        context.startActivity(Intent.createChooser(Intent(Intent.ACTION_SEND).apply {
            type = "text/plain"
            putExtra(Intent.EXTRA_TEXT, text)
        }, "分享诊断日志"))
    }
}

/** 通知权限只主动问一次。 */
internal fun Activity.askNotifications(request: ActivityResultLauncher<String>) {
    if (Build.VERSION.SDK_INT < 33 ||
        checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED) return
    val prefs = getSharedPreferences("ggyc", Context.MODE_PRIVATE)
    if (prefs.getBoolean("askedNotifications", false)) return
    prefs.edit { putBoolean("askedNotifications", true) }
    request.launch(Manifest.permission.POST_NOTIFICATIONS)
}

internal fun Context.toast(text: String) = Toast.makeText(this, text, Toast.LENGTH_SHORT).show()

internal fun Context.copyText(value: String, sensitive: Boolean = false) {
    val clip = ClipData.newPlainText("GG远程", value)
    if (sensitive) {
        clip.description.extras = PersistableBundle().apply {
            putBoolean("android.content.extra.IS_SENSITIVE", true)
        }
    }
    getSystemService(ClipboardManager::class.java).setPrimaryClip(clip)
    if (Build.VERSION.SDK_INT < 33) toast("已复制")
}
