package io.ggyc.android

import org.json.JSONArray
import org.json.JSONObject
import java.util.Locale

internal fun obj(vararg pairs: Pair<String, Any?>) = JSONObject().apply {
    pairs.forEach { (key, value) -> put(key, value ?: JSONObject.NULL) }
}

internal fun JSONObject.text(key: String, fallback: String = "") =
    if (isNull(key)) fallback else optString(key, fallback)

internal fun JSONObject.number(key: String): Double? = optDouble(key).takeIf { it.isFinite() }
internal fun JSONArray?.strings() = this?.let { a -> List(a.length()) { a.getString(it) } }.orEmpty()
internal fun JSONArray?.objects() = this?.let { a -> List(a.length()) { a.getJSONObject(it) } }.orEmpty()
internal fun Double?.metric(unit: String = "", digits: Int = 1) =
    if (this == null) "—" else "%.${digits}f".format(Locale.ROOT, this) + unit
internal fun String.shortId() = if (length <= 12) this else take(4) + "…" + takeLast(4)
internal fun String.maskAddress(): String {
    if (contains(':')) return substringBefore(':') + ":…:" + substringAfterLast(':')
    val octets = split('.')
    return if (octets.size == 4) "${octets[0]}.${octets[1]}.••.${octets[3]}" else this
}
internal fun Int.resolution() = when (this) {
    1440 -> "2K"
    2160 -> "4K"
    else -> "${this}p"
}
internal fun Long.durationText() =
    if (this < 3600) "%d:%02d".format(Locale.ROOT, this / 60, this % 60)
    else "%d:%02d:%02d".format(Locale.ROOT, this / 3600, this / 60 % 60, this % 60)

// 与 peerlink::code::ShortCode 对齐。整段校验，不能把多余的字符截成另一个有效短码。
internal fun normalizeCode(input: String): String? = buildString {
    for (raw in input) {
        if (raw.isWhitespace() || raw in "-－—_") continue
        val c = when (raw) {
            in '０'..'９', in 'Ａ'..'Ｚ', in 'ａ'..'ｚ' -> raw - 0xfee0
            in 'a'..'z', in 'A'..'Z', in '0'..'9' -> raw
            else -> return null
        }.uppercaseChar()
        append(when (c) {
            'I', 'L' -> '1'
            'O' -> '0'
            'U' -> return null
            else -> c
        })
        if (length > 8) return null
    }
}

internal fun String.groupedCode() = chunked(4).joinToString("-")

internal enum class ControlMode(val title: String) { Pad("触控板"), Direct("直触"), Watch("仅观看") }
internal enum class ScaleMode(val title: String) { Fit("适应屏幕"), Fill("铺满"), Native("原始 1:1") }
internal enum class HudStyle(val title: String) {
    Detail("详细"), Compact("精简"), Hidden("隐藏");

    fun next() = entries[(ordinal + 1) % entries.size]
}
internal enum class Dock(val title: String) { Left("左侧"), Right("右侧"), Top("顶部") }
internal enum class VolumeKeys(val title: String) { Local("系统音量"), Wheel("滚轮"), Page("翻页") }
internal enum class Codec(val title: String, val wire: String?) {
    Auto("自动", null), Hevc("HEVC", "hevc"), Avc("H.264", "h264")
}
internal enum class Delay(val title: String, val wire: String) {
    Low("低延迟", "low_latency"), Balanced("均衡", "balanced"), Smooth("流畅", "smooth")
}

internal data class Preset(
    val height: Int = 1080,
    val fps: Int = 60,
    val follow: Boolean = false,
    val high: Boolean = false,
    val codec: Codec = Codec.Auto,
    val latency: Delay = Delay.Low,
    val audio: Boolean = true,
    val offset: Int = 0,
    val hud: HudStyle = HudStyle.Compact,
    /** 线路太差、画面出不来时，临时降低分辨率。 */
    val autoResolution: Boolean = true,
) {
    val quality get() = if (high) "高清" else "标准"
    val label get() = listOf(if (follow) "跟随" else height.resolution(), "$fps fps", quality, codec.title).joinToString(" · ")

    fun toJson() = obj(
        "height" to height, "fps" to fps, "quality" to if (high) "high" else "standard",
        "follow" to follow, "auto_resolution" to autoResolution, "codec" to codec.wire, "latency" to latency.wire,
        "audio" to audio, "offset" to offset, "hud" to hud.name,
    )

    fun negotiated(hud: JSONObject?): Preset {
        val profile = hud?.optJSONObject("profile") ?: return this
        return copy(
            height = profile.optInt("height").takeIf { it in heights } ?: height,
            fps = profile.optInt("fps").takeIf { it in rates } ?: fps,
            high = profile.text("quality", if (high) "high" else "standard") == "high",
            follow = hud.optBoolean("follow", follow),
            codec = Codec.entries.firstOrNull { it.wire == profile.text("codec") } ?: codec,
        )
    }

    // 菜单展示主机实际采用的档位，未修改的字段保留用户希望的值。
    // picked：用户点的是分辨率。临时降档时，点的可能正好是展示的那一档，也要记下来。
    fun applyEdits(shown: Preset, edited: Preset, picked: Boolean = false) = copy(
        height = if (edited.height != shown.height || (!edited.follow && (picked || shown.follow))) edited.height else height,
        fps = if (edited.fps != shown.fps) edited.fps else fps,
        high = if (edited.high != shown.high) edited.high else high,
        follow = if (picked || edited.follow != shown.follow) edited.follow else follow,
        codec = if (edited.codec != shown.codec) edited.codec else codec,
        autoResolution = edited.autoResolution, latency = edited.latency, audio = edited.audio, offset = edited.offset, hud = edited.hud,
    )

    fun lower(): Preset? = when {
        height > 720 -> copy(height = heights.last { it < height }, follow = false)
        fps > 30 -> copy(fps = 30, follow = false)
        else -> null
    }

    // 这些字段只在当前会话生效，其他按设备即时记忆。
    fun persistSessionChanges(original: Preset) =
        copy(codec = original.codec, latency = original.latency, audio = original.audio)

    companion object {
        val heights = listOf(720, 1080, 1440, 2160)
        val rates = listOf(30, 60, 90, 120, 144)
        fun parse(json: JSONObject) = Preset(
            height = json.optInt("height").takeIf { it in heights } ?: 1080,
            fps = json.optInt("fps").takeIf { it in rates } ?: 60,
            follow = json.optBoolean("follow"),
            autoResolution = json.optBoolean("auto_resolution", true),
            high = json.text("quality") == "high",
            codec = Codec.entries.firstOrNull { it.wire == json.text("codec") } ?: Codec.Auto,
            latency = Delay.entries.firstOrNull { it.wire == json.text("latency") } ?: Delay.Low,
            audio = json.optBoolean("audio", true),
            offset = json.optInt("offset").coerceIn(-200, 300) / 5 * 5,
            hud = HudStyle.entries.firstOrNull { it.name == json.text("hud") } ?: HudStyle.Compact,
        )
    }
}

internal data class Settings(
    val name: String,
    val preset: Preset = Preset(),
    val mode: ControlMode = ControlMode.Pad,
    val sensitivity: Float = 1f,
    val natural: Boolean = true,
    val pinchZoom: Boolean = true,
    val vibrate: Boolean = true,
    val keyHaptics: Boolean = true,
    val dock: Dock = Dock.Right,
    val volume: VolumeKeys = VolumeKeys.Local,
    val hardwareInput: Boolean = true,
    val scale: ScaleMode = ScaleMode.Fit,
    val stayAwake: Boolean = true,
    val hardwareVideo: Boolean = true,
    val idleMinutes: Int = 0,
    val updates: UpdateEvery = UpdateEvery.Day,
)

/** 写法与 peerlink::Platform 一致；不认识的系统当作未知。 */
internal enum class Platform(val label: String, val controllerOnly: Boolean = false) {
    WINDOWS("Windows"),
    MACOS("Mac"),
    ANDROID("Android", true),
    LINUX("Linux");

    companion object {
        fun fromWire(value: String) = entries.firstOrNull { it.name.equals(value, ignoreCase = true) }
    }
}

internal data class Device(
    val id: String, val name: String, val platform: Platform? = null,
    /** 对方支持文件传输。旧版本不支持，在线检测后才知道。 */
    val files: Boolean = false,
) {
    /** 手机只能控制别人，界面不提供连接入口。 */
    val controllerOnly get() = platform?.controllerOnly == true
}
internal data class Host(val id: String, val name: String, val addr: String, val platform: Platform? = null)
internal data class LastLink(val route: String, val rtt: Double?, val rounds: Int) {
    fun toJson() = obj("route" to route, "rtt" to rtt, "rounds" to rounds)

    companion object {
        fun parse(json: JSONObject) = LastLink(json.text("route"), json.number("rtt"), json.optInt("rounds"))
    }
}
internal data class Target(val name: String, val device: String? = null, val addr: String? = null, val code: String? = null) {
    val manual get() = addr != null && device == null
    fun toJson() = when {
        addr != null -> obj("kind" to "lan", "addr" to addr, "expected" to device)
        code != null -> obj("kind" to "temp", "code" to code)
        else -> obj("kind" to "device", "device" to requireNotNull(device))
    }
    // 临时码不出现在日志、Intent、通知及持久化状态中。
    override fun toString() = "Target($name)"
}
