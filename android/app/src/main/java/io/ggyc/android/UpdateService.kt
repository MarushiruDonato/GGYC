package io.ggyc.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.IBinder
import android.os.PowerManager
import androidx.compose.runtime.snapshotFlow
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.conflate
import kotlinx.coroutines.flow.takeWhile
import kotlinx.coroutines.launch

/** 下载更新时保持前台，否则切走或锁屏后系统会断开应用的网络。下载结束后自己退出。 */
class UpdateService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val updates get() = (application as GgycApp).updates
    private val manager get() = getSystemService(NotificationManager::class.java)
    private var watching: Job? = null
    private var awake: PowerManager.WakeLock? = null
    private var latest = 0

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        latest = startId
        startForeground(NOTIFICATION, notification(updates.state))
        if (watching?.isActive != true) watching = scope.launch { watch() }
        return START_NOT_STICKY
    }

    private suspend fun watch() {
        awake = getSystemService(PowerManager::class.java).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "ggyc:update").apply {
            setReferenceCounted(false)
            acquire(MAX_AWAKE)
        }
        snapshotFlow { updates.state to updates.done }.conflate()
            .takeWhile { (state) -> state is UpdateState.Downloading }
            .collect { (state) ->
                manager.notify(NOTIFICATION, notification(state))
                // 系统会丢弃更新太频繁的通知
                delay(1_000)
            }
        leave()
    }

    private fun leave() {
        val state = updates.state
        // 不在应用里时留一条结果，点按回到更新弹窗
        val tell = !updates.visible && (state is UpdateState.Ready || state is UpdateState.Broken)
        stopForeground(if (tell) STOP_FOREGROUND_DETACH else STOP_FOREGROUND_REMOVE)
        if (tell) manager.notify(NOTIFICATION, notification(state))
        awake?.release()
        awake = null
        // 同时又来了新的启动请求时不能停，那次还要显示前台通知
        stopSelf(latest)
    }

    /** Android 15 起，这类前台服务每天最多在后台运行 6 小时。 */
    override fun onTimeout(startId: Int, fgsType: Int) {
        watching?.cancel()
        updates.interrupt("系统限制了后台下载的时长，请打开应用重试")
        leave()
    }

    private fun notification(state: UpdateState): Notification {
        manager.createNotificationChannel(NotificationChannel(CHANNEL, "应用更新", NotificationManager.IMPORTANCE_LOW))
        val version = (state as? UpdateState.Found)?.release?.version
        val ongoing = state !is UpdateState.Ready && state !is UpdateState.Broken
        val open = Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        val builder = Notification.Builder(this, CHANNEL).setSmallIcon(R.drawable.ic_stat_ggyc)
            .setContentTitle(when (state) {
                is UpdateState.Ready -> "GG远程 $version 可以安装"
                is UpdateState.Broken -> "更新失败"
                else -> "正在下载更新"
            })
            .setContentText(when (state) {
                is UpdateState.Ready -> "点按返回应用安装"
                is UpdateState.Broken -> state.reason
                else -> "GG远程 ${version ?: ""}"
            })
            .setContentIntent(PendingIntent.getActivity(this, 4, open, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE))
            .setOnlyAlertOnce(true).setOngoing(ongoing).setAutoCancel(!ongoing)
        if (ongoing) {
            val fraction = updates.fraction
            builder.setCategory(Notification.CATEGORY_PROGRESS).setProgress(100, ((fraction ?: 0f) * 100).toInt(), fraction == null)
        }
        return builder.build()
    }

    override fun onDestroy() {
        scope.cancel()
        awake?.release()
        super.onDestroy()
    }

    companion object {
        private const val NOTIFICATION = 50683
        private const val CHANNEL = "ggyc_update"
        private const val MAX_AWAKE = 6 * 60 * 60 * 1000L

        /** 用户点下载时应用在前台，可以启动。系统不允许时照常下载，只是切走后可能中断。 */
        fun start(context: Context) {
            try {
                context.startForegroundService(Intent(context, UpdateService::class.java))
            } catch (_: IllegalStateException) {
            }
        }

        /** 回到应用后，上次的结果通知不用再留着。 */
        fun dismiss(context: Context) = context.getSystemService(NotificationManager::class.java).cancel(NOTIFICATION)
    }
}
