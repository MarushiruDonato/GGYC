package io.ggyc.android

import android.app.Application
import android.os.SystemClock
import androidx.compose.runtime.*
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import org.json.JSONObject

internal enum class Tab(val title: String, val icon: Glyph) {
    Devices("设备", Glyph.Monitor), Connect("连接", Glyph.Share),
    Diagnostics("诊断", Glyph.Activity), Settings("设置", Glyph.Settings)
}

internal data class PairState(
    val local: Boolean = true, val code: String = "", val expires: Long = 0,
    val text: String = "", val busy: Boolean = false, val error: Boolean = false,
)

internal data class ProbeState(
    val device: Device, val step: Int = 0, val text: String = "正在建立直连…",
    val route: JSONObject? = null, val results: JSONObject? = null,
    val running: Boolean = true, val interrupted: Boolean = false,
)

/** 界面读各设备记住的画质。会话中改画质直接写存储（见 SessionController.change），这里不能另存一份。 */
internal class DevicePresets(private val read: (String) -> Preset?, private val write: (String, Preset) -> Unit) {
    /** 只用来让读过它的界面在存储变化后重画。 */
    private var version by mutableIntStateOf(0)

    operator fun get(id: String): Preset? {
        version
        return read(id)
    }

    fun save(id: String, value: Preset) {
        write(id, value)
        reload()
    }

    fun reload() {
        version++
    }
}

internal class MainModel(app: Application) : AndroidViewModel(app) {
    val ggyc = app as GgycApp
    private val prefs = ggyc.prefs
    var tab by mutableStateOf(Tab.Devices)
    var selected by mutableStateOf<String?>(null)
    var temp by mutableStateOf(false)
    var settings by mutableStateOf(prefs.settings())
        private set
    var selfId by mutableStateOf("")
        private set
    var devices by mutableStateOf(emptyList<Device>())
        private set
    private var states by mutableStateOf<Map<String, DevicePresence>>(emptyMap())
    /** 设备列表里排在前面的设备，查完一轮才更新，见 peerlink::presence::Presence::online_first。 */
    var onlineFirst by mutableStateOf(emptySet<String>())
        private set
    val activeDevice: String? get() = ggyc.session.state?.takeUnless { it.terminal }?.target?.device
        ?: probe?.takeIf { it.running }?.device?.id

    fun presence(id: String): DevicePresence {
        ggyc.session.state?.takeIf { it.target.device == id }?.devicePresence()?.let { return it }
        probe?.takeIf { it.running && it.device.id == id }?.let {
            return if (it.route != null) DevicePresence.TESTING else DevicePresence.CONNECTING
        }
        return states[id] ?: if (refreshing) DevicePresence.CHECKING else DevicePresence.UNKNOWN
    }

    var hosts by mutableStateOf(emptyList<Host>())
        private set
    var refreshing by mutableStateOf(false)
        private set
    var scanning by mutableStateOf(false)
        private set
    var scanError by mutableStateOf("")
    var initError by mutableStateOf("")
    var pair by mutableStateOf<PairState?>(null)
        private set
    var report by mutableStateOf<JSONObject?>(null)
        private set
    var doctorError by mutableStateOf("")
    var diagnosing by mutableStateOf(false)
        private set
    var probe by mutableStateOf<ProbeState?>(null)
        private set
    var rename by mutableStateOf<Device?>(null)
    var unpair by mutableStateOf<Device?>(null)
    private val presets = DevicePresets(prefs::preset, prefs::savePreset)
    /** 分屏时会话和这里同时显示着，会话里改了画质要马上重画，否则接着改别的会把它盖回去。 */
    private val unwatchPresets = prefs.watchPresets(presets::reload)
    private val links = mutableStateMapOf<String, LastLink>()
    private var pairing: Job? = null
    private var pairTimeout: Job? = null
    private var testing: Job? = null
    private var probeId = 0L
    private var diagnostic: Job? = null
    private var status: Job? = null
    private var refreshAgain = false
    private var generation = -1

    init { initialize() }

    override fun onCleared() {
        unwatchPresets()
    }

    fun initialize() {
        initError = ""
        viewModelScope.launch {
            attempt({ initError = it }) {
                load(Bridge.init(ggyc))
                ggyc.record("本机身份已加载")
            }
        }
    }

    private fun load(info: JSONObject) {
        selfId = info.getString("id")
        devices = info.optJSONArray("devices").objects().map {
            Device(it.getString("id"), it.getString("name"), Platform.fromWire(it.text("platform")), it.optBoolean("files"))
        }
        presets.reload()
        links.clear()
        devices.forEach { d ->
            prefs.lastLink(d.id)?.let { links[d.id] = it }
        }
        if (devices.none { it.id == selected }) selected = null
    }

    fun refresh() = checkPresence(force = true)

    fun pausePresence() {
        status?.cancel()
        status = null
        refreshAgain = false
        // 切换到局域网页时仍要保留配对提示，不能又把对方标为已配对。
        states = states.filterValues { it.pairingNotice != null }
        refreshing = false
    }

    fun checkPresence(force: Boolean = false) {
        if (selfId.isEmpty()) return
        if (status?.isActive == true) {
            if (force) refreshAgain = true
            return
        }
        status = viewModelScope.launch {
            var reload = force
            try {
                do {
                    refreshAgain = false
                    val network = ggyc.networkGeneration
                    val active = activeDevice
                    val focused = selected
                    fun update(data: JSONObject) {
                        if (!isActive || network != ggyc.networkGeneration || active != activeDevice) return
                        val snapshot = data.optJSONObject("states") ?: return
                        data.optJSONObject("platforms")?.let { known ->
                            devices = devices.map { it.copy(platform = Platform.fromWire(known.text(it.id)) ?: it.platform) }
                        }
                        data.optJSONObject("files")?.let { known ->
                            devices = devices.map { it.copy(files = known.optBoolean(it.id, it.files)) }
                        }
                        states = devices.associate { it.id to DevicePresence.fromWire(snapshot.text(it.id)) }
                        data.optJSONArray("online_first")?.let { ids -> onlineFirst = List(ids.length(), ids::getString).toSet() }
                    }
                    if (reload) refreshing = true
                    attempt({ message ->
                        states = emptyMap()
                        if (reload) ggyc.toast(message)
                    }) {
                        if (reload) load(Bridge.request(obj("op" to "info")))
                        if (devices.isNotEmpty() || reload) {
                            val task = obj("kind" to "online", "active" to active, "selected" to focused, "force" to reload)
                            update(Bridge.run(task, event = ::update))
                        } else states = emptyMap()
                    }
                    reload = refreshAgain
                } while (isActive && (reload || focused != selected))
            } finally {
                // pausePresence already reset the old job. A newer job may
                // own the spinner by the time a cancelled JNI call returns.
                if (isActive) refreshing = false
            }
        }
    }

    suspend fun discover() {
        if (scanning || selfId.isEmpty()) return
        scanning = true
        scanError = ""
        try {
            attempt({ scanError = it }) {
                hosts = Bridge.run(obj("kind" to "discover")).optJSONArray("hosts").objects().map {
                    Host(it.getString("id"), it.getString("name"), it.getString("addr"), Platform.fromWire(it.text("platform")))
                }.filterNot { it.id == selfId }
            }
        } finally {
            scanning = false
        }
    }

    fun diagnose(force: Boolean = false) {
        if (selfId.isEmpty()) return
        val current = ggyc.networkGeneration
        if (!force && generation == current && (report != null || diagnosing)) return
        generation = current
        diagnostic?.cancel()
        diagnostic = viewModelScope.launch {
            diagnosing = true
            doctorError = ""
            report = null
            attempt({ doctorError = it }) {
                report = Bridge.run(obj("kind" to "doctor"))
                ggyc.record("完成网络诊断 · ${report?.text("verdict")}")
            }
            diagnosing = false
        }
    }

    fun showPair(local: Boolean = true) {
        if (selfId.isEmpty()) return
        resumePairing()
        pairing?.cancel()
        pair = PairState(local)
        if (local) startPair(null)
    }

    fun hidePair() {
        resumePairing()
        pairing?.cancel()
        pair = null
    }

    // 切到聊天应用分享本机码时，给已启动的监听留一分钟。未提交的对方码只在内存中保留。
    fun backgroundPairing() {
        val listener = pairing ?: return
        if (pair?.local != true || !listener.isActive) return
        pairTimeout?.cancel()
        pairTimeout = viewModelScope.launch {
            delay(60_000)
            if (pairing === listener && listener.isActive) hidePair()
        }
    }

    fun resumePairing() {
        pairTimeout?.cancel()
        pairTimeout = null
    }

    fun startPair(code: String?) {
        resumePairing()
        val previous = pairing
        previous?.cancel()
        val local = code == null
        pair = PairState(local, busy = true, text = if (local) "正在生成配对码…" else "正在联系对方…")
        pairing = viewModelScope.launch {
            previous?.join()
            attempt({ message -> pair = PairState(local, error = true, text = message) }) {
                val task = obj("kind" to if (local) "listen" else "join", "code" to code, "name" to settings.name)
                val saved = Bridge.run(task) { event ->
                    when (event.text("kind")) {
                        "code" -> pair = PairState(
                            code = event.getString("code"),
                            expires = SystemClock.elapsedRealtime() + event.getLong("seconds") * 1000L,
                            text = "等待对方电脑输入配对码…",
                        )
                        "progress" -> pair = pair?.copy(text = event.text("text"))
                    }
                }
                pair = null
                tab = Tab.Devices
                ggyc.toast("已配对 ${saved.text("name")}")
                ggyc.record("完成配对")
                status?.cancelAndJoin()
                refresh()
            }
        }
    }

    fun save(value: Settings) {
        settings = value
        prefs.save(value)
        ggyc.session.updateGestures(value)
    }

    fun preset(id: String?) = id?.let { presets[it] } ?: settings.preset
    fun link(id: String) = links[id]

    fun savePreset(id: String, value: Preset) = presets.save(id, value)

    fun changeName(device: Device, name: String) {
        if (device.id == selfId) save(settings.copy(name = name))
        else editDevice(obj("op" to "rename", "device" to device.id, "name" to name))
    }

    fun forget(device: Device) {
        if (ggyc.session.state?.target?.device == device.id) ggyc.session.disconnect()
        ggyc.files.forget(device.id)
        editDevice(obj("op" to "forget", "device" to device.id)) { prefs.clear(device.id) }
    }

    private fun editDevice(command: JSONObject, done: () -> Unit = {}) {
        viewModelScope.launch {
            attempt({ ggyc.toast(it) }) {
                Bridge.request(command)
                done()
                status?.cancelAndJoin()
                refresh()
            }
        }
    }

    fun startTest(device: Device) {
        if (ggyc.session.state?.terminal == true) ggyc.session.disconnect()
        if (ggyc.session.state != null) {
            ggyc.toast("请先结束远程会话，再开始测速")
            return
        }
        if (probe?.running == true) return
        probe = ProbeState(device)
        testing = viewModelScope.launch {
            attempt({ stopTest(it) }) {
                val task = obj("kind" to "probe", "name" to settings.name, "device" to device.id)
                val result = Bridge.run(task, started = { probeId = it }) { e ->
                    probe = when (e.text("kind")) {
                        "progress" -> probe?.copy(text = e.text("text"))
                        "route" -> probe?.copy(route = e)
                        "probe" -> probe?.copy(step = e.getInt("step"), text = e.text("text"), results = e)
                        else -> probe
                    }
                }
                probeId = 0L
                probe = probe?.copy(running = false, step = 3, text = "网络测试完成", results = result)
            }
        }
    }

    private fun cancelTest() {
        testing?.cancel()
        Bridge.close(probeId)
        probeId = 0L
    }

    fun stopTest(reason: String = "测试已取消") {
        cancelTest()
        probe = probe?.copy(running = false, interrupted = true, text = reason)
    }

    fun dismissTest() {
        cancelTest()
        probe = null
    }
}
