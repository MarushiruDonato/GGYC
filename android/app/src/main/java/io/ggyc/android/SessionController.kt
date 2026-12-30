package io.ggyc.android

import android.content.Intent
import android.graphics.Bitmap
import android.os.SystemClock
import android.util.Base64
import android.view.Surface
import androidx.compose.runtime.*
import kotlinx.coroutines.*
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.Executors
import java.util.concurrent.Future
import java.util.concurrent.TimeUnit

internal enum class Phase(val title: String) {
    Connecting("连接中"), Playing("会话中"), Recovering("恢复画面中"),
    Reconnecting("重新连接中"), Failed("连接失败"), Ended("被对方断开")
}

internal data class RemoteCursor(val bitmap: Bitmap, val x: Int, val y: Int, val widthRatio: Float)

internal data class SessionState(
    val target: Target,
    val preset: Preset,
    val mode: ControlMode,
    val phase: Phase = Phase.Connecting,
    val step: Int = 0,
    val message: String = "正在联系对方…",
    val id: Long = 0,
    val retry: Int = 0,
    val route: String = "",
    val rounds: Int = 0,
    val warning: String = "",
    val width: Int = 1920,
    val height: Int = 1080,
    val hud: JSONObject? = null,
    val cursor: RemoteCursor? = null,
    val cursorVisible: Boolean = true,
    /** 这台电脑已配对并支持文件传输。 */
    val files: Boolean = false,
) {
    val connected get() = phase == Phase.Playing
    val terminal get() = phase == Phase.Failed || phase == Phase.Ended
    val linked get() = !terminal && route.isNotEmpty()

    fun nextRetry(verified: Boolean, streamed: Boolean) =
        if (!terminal && verified && streamed && retry < 3) retry + 1 else null

    /** 后台没有画面可显示，重连后收到数据就算成功，重试次数重新给足。 */
    fun received(background: Boolean, rxMbps: Double) = if (background && rxMbps > 0) copy(retry = 0) else this

    fun playing(width: Int, height: Int) =
        copy(phase = Phase.Playing, retry = 0, width = width, height = height, message = "正在串流")
}

internal enum class FrameStep { Wait, Keyframe, Expire }

/** 等首帧的时限：12 秒没有画面请求一次关键帧，再过 8 秒结束会话。 */
internal class FrameWait(private var since: Long) {
    private var asked: Long? = null

    /** 数据一直在到，只是没收齐画面：线路的问题，时限重新算。 */
    fun starved(now: Long) {
        since = now
        asked = null
    }

    fun poll(now: Long): FrameStep {
        val at = asked
        if (at != null) return if (now - at >= 8_000) FrameStep.Expire else FrameStep.Wait
        if (now - since < 12_000) return FrameStep.Wait
        asked = now
        return FrameStep.Keyframe
    }
}

/** 应用持有一个会话。Activity 只借用输出 Surface，旋转、后台及画中画不拥有网络连接。 */
internal class SessionController(private val app: GgycApp) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val videoThread = Executors.newSingleThreadExecutor { Thread(it, "ggyc-video") }
    private val audioThread = Executors.newSingleThreadExecutor { Thread(it, "ggyc-audio") }
    private var attempt: Job? = null
    private var idleCheck: Job? = null
    private var watchdog: Job? = null
    private var frameWait: FrameWait? = null
    private var surface: Surface? by mutableStateOf(null)
    /** 各个 Surface 上最近一次的解码。退出后马上重进时，新页面的画面会先接上，旧的才收回。 */
    private val decoding = mutableMapOf<Surface, Future<*>>()
    val inBackground get() = surface == null && state?.linked == true
    lateinit var handle: HandlePosition
        private set
    lateinit var router: InputRouter
        private set
    var hudRight by mutableStateOf(true)
    var hudBottom by mutableStateOf(true)
    var landscape by mutableStateOf(true)
    private var hintAfter by mutableLongStateOf(0L)
    fun showBandwidthHint() = SystemClock.elapsedRealtime() >= hintAfter
    fun dismissBandwidthHint() { hintAfter = SystemClock.elapsedRealtime() + 300_000 }

    private var lastInput = 0L
    private var lastPresentedEpoch = -1L
    var serviceGeneration = 0L
        private set
    private var promotedGeneration = -1L
    private var foreground = false
    private var verified = false
    private var streamed = false
    /** 被控端正在恢复画面。这段时间没有首帧是正常的，由原生会话判断恢复是否超时。 */
    private var hostRecovering = false
    private var pairedId: String? = null
    private var initial = Preset()
    private var lastLink: LastLink? = null
    @Volatile private var videoToken = 0L
    @Volatile private var audioToken = 0L

    var state by mutableStateOf<SessionState?>(null)
        private set
    /** 测试用，只管一次会话：会话结束后恢复为不模拟，断线自动重连时不变。 */
    var networkSim by mutableStateOf(NetworkSim())
        private set
    var settings by mutableStateOf(app.prefs.settings())
        private set

    // 同步即时操控偏好。后台会话保留自己的方向、画面模式及连接预设。
    fun updateGestures(value: Settings) {
        if (state == null) return
        if (settings.pinchZoom && !value.pinchZoom) router.view = router.view.resetZoom()
        if ((settings.hardwareInput && !value.hardwareInput) || settings.volume != value.volume) router.release()
        router.sensitivity = value.sensitivity
        settings = settings.copy(
            natural = value.natural, pinchZoom = value.pinchZoom,
            vibrate = value.vibrate, keyHaptics = value.keyHaptics,
            sensitivity = value.sensitivity, volume = value.volume,
            hardwareInput = value.hardwareInput, stayAwake = value.stayAwake,
        )
    }

    fun servicePromoted(generation: Long) {
        promotedGeneration = generation
    }

    fun start(target: Target, preset: Preset, settings: Settings, watch: Boolean, paired: String?) {
        if (state != null) return
        this.settings = settings
        handle = HandlePosition(settings.dock)
        landscape = true
        hudRight = true
        hudBottom = true
        router = InputRouter(::input, settings.sensitivity).also { it.view = Viewport(mode = settings.scale) }
        hintAfter = 0L
        pairedId = paired
        initial = preset
        state = SessionState(target, preset, if (watch) ControlMode.Watch else settings.mode)
        retry()
    }

    fun retry() {
        val current = state ?: return
        if (current.phase == Phase.Ended) return
        router.release()
        verified = false
        streamed = false
        lastLink = null
        lastInput = SystemClock.elapsedRealtime()
        idleCheck?.cancel()
        if (settings.idleMinutes > 0) idleCheck = scope.launch {
            while (isActive) {
                delay(5000)
                if (SystemClock.elapsedRealtime() - lastInput >= settings.idleMinutes * 60_000L) {
                    app.toast("长时间无操作，已断开会话")
                    disconnect()
                    break
                }
            }
        }
        state = current.copy(phase = Phase.Connecting, message = "正在联系对方…", step = 0, retry = 0)
        try {
            serviceGeneration++
            app.startForegroundService(Intent(app, SessionService::class.java).putExtra(SessionService.GENERATION, serviceGeneration))
        } catch (_: IllegalStateException) {
            fail("无法启动会话服务，请从前台重新连接。")
            return
        }
        connect(0)
    }

    private fun connect(retry: Int) {
        cancelAttempt()
        router.textSender = null
        val current = state ?: return
        lastPresentedEpoch = -1L
        hostRecovering = false
        state = current.copy(
            phase = if (retry == 0) Phase.Connecting else Phase.Reconnecting, retry = retry,
            message = if (retry == 0) "正在联系对方…" else "正在重新建立直连…",
            step = 0, id = 0, hud = null, cursor = null, cursorVisible = true, route = "", rounds = 0,
        )
        app.record(if (retry == 0) "发起连接" else "重新连接 $retry/3")
        attempt = scope.launch {
            if (retry > 0) delay(750L * retry)
            attempt({ error -> lost(error) }) {
                val codecs = withContext(Dispatchers.Default) { VideoDecoder.supported }
                val task = obj(
                    "kind" to "connect", "target" to current.target.toJson(), "name" to settings.name,
                    "control" to (current.mode != ControlMode.Watch), "preset" to current.preset.toJson(),
                    "codecs" to JSONArray(codecs), "sim" to networkSim.toJson(),
                )
                val outcome = Bridge.run(task, started = { id ->
                    state = state?.copy(id = id)
                    Bridge.action(id, "foreground", "enabled" to foreground)
                    startVideo()
                }, event = ::event)
                when {
                    outcome.optBoolean("ended") -> fail(outcome.text("message", "远程电脑已结束本次会话。"), ended = true)
                    outcome.optBoolean("closed") -> disconnect()
                    else -> lost("远程连接已中断")
                }
            }
        }
    }

    private fun event(e: JSONObject) {
        val s = state ?: return
        when (e.text("kind")) {
            "progress" -> state = s.copy(step = e.optInt("step"), message = e.text("text"))
            "input_capabilities" -> {
                val id = s.id
                router.textSender = if (e.optBoolean("unicode")) { text -> sendText(id, text) } else null
            }
            "linked" -> {
                verified = e.optBoolean("verified") && pairedId != null
                state = s.copy(route = e.text("route"), rounds = e.optInt("rounds"), warning = e.text("warning"))
                app.record("直连建立 · ${e.text("route")}")
                if (s.preset.audio) startAudio()
                waitForFrame()
            }
            "recovering" -> {
                if (e.optLong("epoch") <= lastPresentedEpoch || s.terminal) return
                app.record("暂停输入，等待恢复画面")
                state = s.copy(phase = Phase.Recovering, message = "远程画面正在恢复，已暂停控制")
                hostRecovering = e.optBoolean("active")
                waitForFrame()
            }
            "hud" -> {
                state = s.copy(hud = e).received(surface == null, e.optDouble("rx"))
                // “上次线路”会存下来，不能把模拟的延迟当成真的
                if (s.connected && e.optJSONObject("profile") != null && pairedId != null && NetworkSim.describe(e) == null) {
                    lastLink = LastLink(e.text("route"), e.number("rtt"), s.rounds)
                }
            }
            "starved" -> frameWait?.starved(SystemClock.uptimeMillis())
            "files" -> state = s.copy(files = e.optBoolean("supported"))
            "visible" -> state = s.copy(cursorVisible = e.optBoolean("visible"))
            "cursor" -> {
                val w = e.getInt("w")
                val h = e.getInt("h")
                val rgba = Base64.decode(e.getString("rgba"), Base64.DEFAULT)
                val pixels = IntArray(w * h) { i ->
                    val p = i * 4
                    (rgba[p + 3].toInt() shl 24) or ((rgba[p].toInt() and 255) shl 16) or
                        ((rgba[p + 1].toInt() and 255) shl 8) or (rgba[p + 2].toInt() and 255)
                }
                val bitmap = Bitmap.createBitmap(pixels, w, h, Bitmap.Config.ARGB_8888)
                val scale = w * e.optInt("scale", 100) / 100f / e.optInt("source").coerceAtLeast(1)
                state = s.copy(cursor = RemoteCursor(bitmap, e.getInt("x"), e.getInt("y"), scale))
            }
        }
    }

    private fun lost(reason: String) {
        val s = state ?: return
        val retry = s.nextRetry(verified, streamed)
        if (retry != null) connect(retry) else fail(reason)
    }

    fun networkChanged() {
        // 默认网络变化不代表已有 QUIC 连接断开。真正掉线由连接任务报告。
        scope.launch {
            attempt({ app.record("网络切换通知未送达") }) { Bridge.request(obj("op" to "network_change")) }
        }
    }

    private fun waitForFrame() {
        watchdog?.cancel()
        if (hostRecovering || surface == null || state?.linked != true || state?.connected == true) return
        val wait = FrameWait(SystemClock.uptimeMillis()).also { frameWait = it }
        watchdog = scope.launch {
            while (isActive) {
                delay(250)
                when (wait.poll(SystemClock.uptimeMillis())) {
                    FrameStep.Wait -> {}
                    FrameStep.Keyframe -> {
                        val id = state?.id ?: return@launch
                        app.record("首帧超时，请求关键帧")
                        Bridge.action(id, "keyframe")
                    }
                    FrameStep.Expire -> fail("已连接，但没有可显示的画面。请在电脑上检查采集与编码，或试用 H.264 和较低分辨率。")
                }
            }
        }
    }

    private fun startVideo() {
        val s = state ?: return
        val out = surface ?: return
        if (s.id == 0L || s.terminal) return
        if (s.connected) state = s.copy(phase = Phase.Recovering, message = "正在恢复画面…")
        val token = ++videoToken
        Bridge.action(s.id, "surface", "enabled" to true)
        waitForFrame()
        decoding[out] = videoThread.submit {
            try {
                VideoDecoder(s.id, out, settings.hardwareVideo, { token == videoToken }, preparing = {
                    val now = state
                    if (token == videoToken && now?.id == s.id && now.connected) {
                        state = now.copy(phase = Phase.Recovering, message = "正在切换画面，已暂停控制")
                        waitForFrame()
                    }
                }) { epoch, width, height, name ->
                    val now = state
                    if (token == videoToken && now?.id == s.id && !now.terminal &&
                        Bridge.action(s.id, "displayed", "epoch" to epoch)) {
                        lastPresentedEpoch = epoch
                        hostRecovering = false
                        watchdog?.cancel()
                        if (!streamed) app.record("首帧已显示 · $name · ${width}×$height")
                        streamed = true
                        state = now.playing(width, height)
                    }
                }.run()
            } catch (e: Exception) {
                scope.launch {
                    if (token == videoToken) fail("视频解码失败。${e.message.orEmpty()}")
                }
            }
        }
    }

    private fun startAudio() {
        val id = state?.id ?: return
        val token = ++audioToken
        audioThread.execute {
            try {
                OpusAudio(app, id, { token == audioToken }) {
                    if (token == audioToken) {
                        app.record("其他应用接管声音，已静音")
                        state?.preset?.let { change(it.copy(audio = false)) }
                    }
                }.run()
            } catch (_: Exception) {
                scope.launch {
                    if (token == audioToken) {
                        app.record("声音播放失败")
                        state?.preset?.let { change(it.copy(audio = false)) }
                        app.toast("声音播放失败，已切为静音")
                    }
                }
            }
        }
    }

    fun attach(out: Surface) {
        surface = out
        startVideo()
    }

    /** 返回后系统就收回 [out]，所以要等用它的解码器停下。解码线程不会反过来等主线程，设上限只防厂商解码器卡住。 */
    fun detach(out: Surface) {
        if (surface === out) {
            surface = null
            videoToken++
            watchdog?.cancel()
            state?.let {
                Bridge.action(it.id, "surface", "enabled" to false)
                if (it.connected) state = it.copy(phase = Phase.Recovering, message = "正在恢复画面…")
            }
        }
        decoding.remove(out)?.let { runCatching { it.get(300, TimeUnit.MILLISECONDS) } }
    }

    fun setForeground(enabled: Boolean) {
        foreground = enabled
        state?.let { Bridge.action(it.id, "foreground", "enabled" to enabled) }
    }

    private fun canControl(s: SessionState) = foreground && s.connected && s.mode != ControlMode.Watch

    private fun sendText(id: Long, text: String): Boolean {
        val s = state ?: return false
        if (id != s.id || !canControl(s) || !Bridge.action(id, "text", "text" to text)) return false
        lastInput = SystemClock.elapsedRealtime()
        return true
    }

    fun input(kind: Int, a: Int = 0, b: Int = 0): Boolean {
        val s = state ?: return false
        if (kind != 5 && !canControl(s)) return false
        if (s.id == 0L || !Native.input(s.id, kind, a, b)) return false
        if (kind != 5) lastInput = SystemClock.elapsedRealtime()
        return true
    }

    fun mode(value: ControlMode) {
        val s = state ?: return
        input(5)
        state = s.copy(mode = value)
        Bridge.action(s.id, "control", "enabled" to (value != ControlMode.Watch))
    }

    fun monitor(index: Int) {
        val s = state ?: return
        input(5)
        Bridge.action(s.id, "monitor", "index" to index)
    }

    /** 会话中立即生效，没有会话时留给下一次连接。 */
    fun simulate(sim: NetworkSim) {
        networkSim = sim
        state?.takeUnless { it.terminal }?.let {
            if (!Bridge.action(it.id, "network_sim", "sim" to sim.toJson()) && it.id != 0L) app.record("模拟网络没有生效")
        }
    }

    /** picked：用户点的是分辨率，和记着的一样也要告诉原生端，因为实际可能正临时降了档。 */
    fun change(preset: Preset, picked: Boolean = false) {
        val s = state ?: return
        state = s.copy(preset = preset)
        if (picked || preset.copy(hud = s.preset.hud) != s.preset) {
            Bridge.action(s.id, "preset", "preset" to preset.toJson(), "picked" to picked)
        }
        if (s.preset.audio != preset.audio) {
            if (preset.audio) startAudio() else audioToken++
        }
        pairedId?.let { app.prefs.savePreset(it, preset.persistSessionChanges(initial)) }
    }

    private fun cancelAttempt() {
        videoToken++
        audioToken++
        watchdog?.cancel()
        // 先让原生端停止接收输入，避免旧任务占用下一次连接的名额。close 支持重复调用。
        state?.let { Bridge.close(it.id) }
        attempt?.cancel()
        attempt = null
    }

    private fun finish() {
        cancelAttempt()
        idleCheck?.cancel()
        val peer = pairedId
        if (peer != null) lastLink?.let { app.prefs.saveLink(peer, it) }
        // 不能在 onStartCommand 前停止尚未提到前台的服务。此时由服务履行启动契约后自行退出。
        if (promotedGeneration == serviceGeneration) {
            promotedGeneration = -1
            app.stopService(Intent(app, SessionService::class.java))
        }
    }

    fun fail(reason: String, ended: Boolean = false) {
        val s = state ?: return
        state = s.copy(phase = if (ended) Phase.Ended else Phase.Failed, message = reason)
        networkSim = NetworkSim()
        app.record(if (ended) "对方已结束会话" else "连接失败 · 阶段 ${s.step + 1}")
        finish()
    }

    fun disconnect() {
        val s = state ?: return
        finish()
        // 已经失败的会话在那时就恢复了，之后选的是给下一次连接的
        if (!s.terminal) networkSim = NetworkSim()
        state = null
        pairedId = null
        app.record("会话已关闭")
    }
}
