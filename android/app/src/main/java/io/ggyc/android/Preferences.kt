package io.ggyc.android

import android.content.Context
import android.content.SharedPreferences
import android.os.Build
import androidx.core.content.edit
import org.json.JSONArray
import org.json.JSONObject

internal class Preferences(app: Context) {
    private val data = app.getSharedPreferences("ggyc", Context.MODE_PRIVATE)

    private inline fun <reified T : Enum<T>> enum(key: String, default: T) =
        enumValues<T>().firstOrNull { it.name == data.getString(key, null) } ?: default

    private fun json(key: String): JSONObject? =
        data.getString(key, null)?.let { runCatching { JSONObject(it) }.getOrNull() }

    fun settings() = Settings(
        name = data.getString("name", null) ?: Build.MODEL.takeIf { it.isNotBlank() } ?: "Android",
        preset = preset(null) ?: Preset(),
        mode = enum("mode", ControlMode.Pad),
        sensitivity = data.getFloat("sensitivity", 1f).coerceIn(.5f, 3f),
        natural = data.getBoolean("natural", true),
        pinchZoom = data.getBoolean("pinchZoom", true),
        vibrate = data.getBoolean("vibrate", true),
        keyHaptics = data.getBoolean("keyHaptics", true),
        dock = enum("dock", Dock.Right),
        volume = enum("volume", VolumeKeys.Local),
        hardwareInput = data.getBoolean("hardwareInput", true),
        scale = enum("scale", ScaleMode.Fit),
        stayAwake = data.getBoolean("stayAwake", true),
        hardwareVideo = data.getBoolean("hardwareVideo", true),
        idleMinutes = data.getInt("idle", 0),
        updates = enum("updates", UpdateEvery.Day),
    )

    fun save(settings: Settings) = with(settings) {
        data.edit {
            putString("name", name).putString("preset", preset.toJson().toString())
                .putString("mode", mode.name).putFloat("sensitivity", sensitivity)
                .putBoolean("natural", natural).putBoolean("vibrate", vibrate)
                .putBoolean("pinchZoom", pinchZoom).putBoolean("keyHaptics", keyHaptics)
                .putString("dock", dock.name).putString("volume", volume.name)
                .putBoolean("hardwareInput", hardwareInput).putString("scale", scale.name)
                .putBoolean("stayAwake", stayAwake).putBoolean("hardwareVideo", hardwareVideo)
                .putInt("idle", idleMinutes).putString("updates", updates.name)
        }
    }

    /** 上次成功检查更新的时间。 */
    var updateChecked: Long
        get() = data.getLong("updateChecked", 0)
        set(value) = data.edit { putLong("updateChecked", value) }

    /** 用户已经同意更新、还没装完的版本。 */
    var updatePending: String?
        get() = data.getString("updatePending", null)
        set(value) = data.edit { putString("updatePending", value) }

    /** 用户选择跳过的版本，不再自动提醒。 */
    var updateSkipped: String?
        get() = data.getString("updateSkipped", null)
        set(value) = data.edit { putString("updateSkipped", value) }

    fun preset(id: String?) = json(if (id == null) "preset" else "preset/$id")?.let(Preset::parse)

    fun savePreset(id: String, value: Preset) =
        data.edit { putString("preset/$id", value.toJson().toString()) }

    /** 有设备记住的画质变了就调用 [changed]。返回的函数用来停止，不再用时要调用。 */
    fun watchPresets(changed: () -> Unit): () -> Unit {
        // 系统只留弱引用，靠返回的函数拿着它
        val listener = SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
            if (key?.startsWith("preset/") == true) changed()
        }
        data.registerOnSharedPreferenceChangeListener(listener)
        return { data.unregisterOnSharedPreferenceChangeListener(listener) }
    }

    fun lastLink(id: String) = json("last/$id")?.let(LastLink::parse)

    fun saveLink(id: String, link: LastLink) =
        data.edit { putString("last/$id", link.toJson().toString()) }

    /** 收藏的文件夹。[id] 为空时是手机上的。 */
    fun favorites(id: String?) = strings(if (id == null) "favorites" else "favorites/$id")

    fun saveFavorites(id: String?, paths: List<String>) =
        data.edit { putString(if (id == null) "favorites" else "favorites/$id", JSONArray(paths).toString()) }

    /** 平板上文件列表的日期、大小两列宽度。 */
    fun columns(side: Side) = strings("columns/${side.name}").mapNotNull { it.toFloatOrNull() }.takeIf { it.size == 2 }

    fun saveColumns(side: Side, widths: List<Float>) =
        data.edit { putString("columns/${side.name}", JSONArray(widths.map { it.toString() }).toString()) }

    private fun strings(key: String) =
        data.getString(key, null)?.let { runCatching { JSONArray(it).strings() }.getOrNull() }.orEmpty()

    fun clear(id: String) = data.edit { remove("preset/$id").remove("last/$id").remove("favorites/$id") }
}
