package io.ggyc.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder

/** 非导出服务，不从 Intent 恢复短码或自动重连。 */
class SessionService : Service() {
    private var generation = -1L
    private val controller get() = (application as GgycApp).session
    /** 会话期间不让 Wi-Fi 省电：休眠时画面的包会攒一阵才一起到，补发的也赶不上。只在亮屏、应用在前台时起作用。 */
    private var wifi: WifiManager.WifiLock? = null
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val requested = intent?.getLongExtra(GENERATION, -1) ?: -1
        val current = controller.serviceGeneration
        // 通知使用 getService，过期通知的“断开”不能结束下一次连接。
        if (intent?.action == STOP) {
            if (requested == current) controller.disconnect()
            if (controller.state?.terminal != false) stopSelf(startId)
            return START_NOT_STICKY
        }
        // startForegroundService 的每次启动都先兑现前台通知，再处理快速取消、失败或旧请求。
        val channel = NotificationChannel(CHANNEL, "远程会话", NotificationManager.IMPORTANCE_LOW)
        getSystemService(NotificationManager::class.java).createNotificationChannel(channel)
        val state = controller.state?.takeUnless { it.terminal }
        if (state == null) {
            startForeground(NOTIFICATION, Notification.Builder(this, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_ggyc)
                .setContentTitle("GG远程").setOnlyAlertOnce(true).build())
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf(startId)
            return START_NOT_STICKY
        }
        // 旧启动请求和新会话交错到达时，保留活跃会话的通知和服务，不让旧请求取得所有权。
        startForeground(NOTIFICATION, notification(state, current))
        if (wifi == null) wifi = keepWifiAwake()
        if (requested == current) {
            generation = current
            controller.servicePromoted(current)
        }
        return START_NOT_STICKY
    }

    /** 没有 Wi-Fi 的设备上取不到这个系统服务，返回 null。 */
    private fun keepWifiAwake(): WifiManager.WifiLock? {
        val manager: WifiManager? = applicationContext.getSystemService(WifiManager::class.java)
        val mode = if (Build.VERSION.SDK_INT >= 29) WifiManager.WIFI_MODE_FULL_LOW_LATENCY
            else @Suppress("DEPRECATION") WifiManager.WIFI_MODE_FULL_HIGH_PERF
        return manager?.createWifiLock(mode, "ggyc:session")?.apply {
            setReferenceCounted(false)
            acquire()
        }
    }

    private fun notification(state: SessionState, generation: Long): Notification {
        val open = PendingIntent.getActivity(
            this, 1, Intent(this, SessionActivity::class.java),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val close = PendingIntent.getService(
            this, generation.toInt(), Intent(this, SessionService::class.java).setAction(STOP).putExtra(GENERATION, generation),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_stat_ggyc)
            .setContentTitle("GG远程 · ${if (state.target.manual) "手动 IP 连接" else state.target.name}")
            .setContentText("远程会话 · 点按返回画面")
            .setCategory(Notification.CATEGORY_SERVICE)
            .setVisibility(Notification.VISIBILITY_PRIVATE)
            .setContentIntent(open).setOngoing(true).setOnlyAlertOnce(true)
            .addAction(Notification.Action.Builder(null, "返回画面", open).build())
            .addAction(Notification.Action.Builder(null, "断开连接", close).build())
            .build()
    }

    override fun onDestroy() {
        wifi?.release()
        wifi = null
        if (generation == controller.serviceGeneration && controller.state?.terminal == false) controller.disconnect()
        super.onDestroy()
    }

    companion object {
        private const val NOTIFICATION = 50680
        const val GENERATION = "generation"
        const val CHANNEL = "ggyc_session"
        const val STOP = "io.ggyc.android.STOP"
    }
}
