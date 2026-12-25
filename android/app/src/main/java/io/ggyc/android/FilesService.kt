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
import kotlinx.coroutines.launch

/** 有文件在传时保持前台，切到别的应用或锁屏后接着传。传完、暂停或断线后自己退出。 */
class FilesService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val files get() = (application as GgycApp).files
    private var watching: Job? = null
    private var awake: PowerManager.WakeLock? = null
    private var latest = 0

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        latest = startId
        running = true
        if (intent?.action == PAUSE) files.pause()
        startForeground(NOTIFICATION, notification(files.queue, true))
        if (watching?.isActive != true) watching = scope.launch { watch() }
        return START_NOT_STICKY
    }

    private suspend fun watch() {
        // 息屏后处理器休眠会让传输停住
        awake = getSystemService(PowerManager::class.java).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "ggyc:files").apply {
            setReferenceCounted(false)
            acquire(MAX_AWAKE)
        }
        val manager = getSystemService(NotificationManager::class.java)
        try {
            snapshotFlow { files.queue to files.busy }.conflate().collect { (queue, busy) ->
                if (!busy) throw Finished()
                manager.notify(NOTIFICATION, notification(queue, true))
                // 系统会丢弃更新太频繁的通知
                delay(1_000)
            }
        } catch (_: Finished) {
            leave()
        }
    }

    private class Finished : Exception() {
        override fun fillInStackTrace() = this
    }

    private fun leave(reason: String? = null) {
        val queue = files.queue
        val tell = !files.visible && queue.tasks.any { !it.past }
        stopForeground(if (tell) STOP_FOREGROUND_DETACH else STOP_FOREGROUND_REMOVE)
        // 不在页面上时留一条结果，点按回到传输队列
        if (tell) getSystemService(NotificationManager::class.java).notify(NOTIFICATION, notification(queue, false, reason))
        if (!files.attached) files.close()
        release()
        // 同时又来了新的启动请求时不能停，那次还要显示前台通知
        stopSelf(latest)
    }

    /** Android 15 起，这类前台服务每天最多在后台运行 6 小时。 */
    override fun onTimeout(startId: Int, fgsType: Int) {
        files.pause()
        files.stopWork()
        val reason = "系统限制了后台传输的时长，已暂停"
        files.say(reason)
        watching?.cancel()
        // 暂停还没反映到队列里，通知直接写原因
        leave(reason)
    }

    private fun notification(queue: TransferQueue, ongoing: Boolean, reason: String? = null): Notification {
        val app = application as GgycApp
        getSystemService(NotificationManager::class.java)
            .createNotificationChannel(NotificationChannel(CHANNEL, "文件传输", NotificationManager.IMPORTANCE_LOW))
        val work = files.work.takeIf { !queue.busy }
        val flags = PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        val builder = Notification.Builder(this, CHANNEL).setSmallIcon(R.drawable.ic_stat_ggyc)
            .setContentTitle("文件传输" + files.device?.let { " · ${it.name}" }.orEmpty())
            .setContentText(reason ?: when {
                queue.conflict != null -> "有同名文件等待确认"
                work != null -> work.label
                else -> queue.summary.second
            })
            .setVisibility(Notification.VISIBILITY_PRIVATE).setOnlyAlertOnce(true).setOngoing(ongoing).setAutoCancel(!ongoing)
        files.device?.let {
            builder.setContentIntent(PendingIntent.getActivity(this, 2, app.filesIntent(it).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP), flags))
        }
        if (ongoing) builder.setCategory(Notification.CATEGORY_PROGRESS)
            .setProgress(100, (queue.fraction * 100).toInt(), work != null || queue.fraction == 0f)
        if (ongoing && work == null) {
            val pause = PendingIntent.getService(this, 3, Intent(this, FilesService::class.java).setAction(PAUSE), flags)
            builder.addAction(Notification.Action.Builder(null, "全部暂停", pause).build())
        }
        return builder.build()
    }

    private fun release() {
        running = false
        awake?.release()
        awake = null
    }

    override fun onDestroy() {
        scope.cancel()
        release()
        super.onDestroy()
    }

    companion object {
        var running = false
            private set
        private const val NOTIFICATION = 50682
        private const val CHANNEL = "ggyc_files"
        private const val PAUSE = "io.ggyc.android.PAUSE_FILES"
        private const val MAX_AWAKE = 6 * 60 * 60 * 1000L

        /** 只在页面可见时调用。系统不允许时照常传，只是切到后台后可能被停下。 */
        fun start(context: Context) {
            try {
                context.startForegroundService(Intent(context, FilesService::class.java))
            } catch (_: IllegalStateException) {
            }
        }
    }
}
