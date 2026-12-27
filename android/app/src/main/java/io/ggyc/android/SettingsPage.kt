package io.ggyc.android

import android.content.Intent
import androidx.core.net.toUri
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Slider
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONArray
import java.net.HttpURLConnection
import java.net.URL

private const val repo = "https://github.com/MarushiruDonato/GGYC"

@Composable
internal fun SettingsPage(vm: MainModel) {
    val context = LocalContext.current
    val s = vm.settings
    val scope = rememberCoroutineScope()
    var expanded by remember { mutableStateOf(false) }
    var version by remember { mutableStateOf("") }
    var checking by remember { mutableStateOf(false) }

    fun open(url: String) {
        runCatching { context.startActivity(Intent(Intent.ACTION_VIEW, url.toUri())) }
            .onFailure { context.toast("请安装浏览器后重试") }
    }

    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp, 10.dp, 16.dp, 28.dp),
        verticalArrangement = Arrangement.spacedBy(13.dp),
    ) {
        Heading("设置")
        Block {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                PixelLogo(38.dp)
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    Label(s.name, 17, bold = true)
                    Label("本机 · Android 主控端", 12, palette.muted)
                }
                Tool(Glyph.Edit, "修改本机名称", background = palette.selected) { vm.rename = Device(vm.selfId, s.name) }
            }
            HorizontalDivider(color = palette.line)
            Row(verticalAlignment = Alignment.CenterVertically) {
                Label(vm.selfId.shortId(), 13, palette.sub, mono = true, modifier = Modifier.weight(1f))
                Tool(Glyph.Copy, "复制本机设备 ID") { context.copyText(vm.selfId) }
                Action("配对", icon = Glyph.Plus, primary = true, compact = true) { vm.showPair() }
            }
        }
        Label("操控与手势", 15, bold = true)
        Block {
            Label("默认触控模式", 12, palette.sub)
            Segments(listOf(ControlMode.Pad, ControlMode.Direct), s.mode, title = { it.title }) { vm.save(s.copy(mode = it)) }
            Row {
                Label("指针灵敏度", 13, modifier = Modifier.weight(1f))
                Label(s.sensitivity.toDouble().metric("×"), 13, mono = true)
            }
            Slider(s.sensitivity, { vm.save(s.copy(sensitivity = it)) }, valueRange = .5f..3f, steps = 24)
            Toggle("自然滚动", s.natural) { vm.save(s.copy(natural = it)) }
            Toggle("双指缩放", s.pinchZoom) { vm.save(s.copy(pinchZoom = it)) }
            Label(
                if (s.pinchZoom) "双指同向滑动可滚动页面，张开或合拢可缩放。放大后双指按住再拖动可平移（直触时直接拖动），三指双击复原。"
                else "远程控制时双指滑动只滚动页面。关闭缩放后，画面恢复到原来的比例。",
                12, palette.muted, lines = 4,
            )
            Toggle("虚拟按键振动反馈", s.keyHaptics) { vm.save(s.copy(keyHaptics = it)) }
            Toggle("长按振动反馈", s.vibrate) { vm.save(s.copy(vibrate = it)) }
            Label("把手停靠边", 12, palette.sub)
            Segments(Dock.entries, s.dock, title = { it.title }) { vm.save(s.copy(dock = it)) }
            Label("音量键", 12, palette.sub)
            Segments(VolumeKeys.entries, s.volume, title = { it.title }) { vm.save(s.copy(volume = it)) }
            Toggle("外接键鼠直通", s.hardwareInput) { vm.save(s.copy(hardwareInput = it)) }
        }
        Label("画面与声音", 15, bold = true)
        Block {
            Row(
                Modifier.fillMaxWidth().clip(ButtonShape).clickable { expanded = !expanded }.heightIn(min = 50.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(Modifier.weight(1f)) {
                    Label("默认预设", bold = true)
                    Label(s.preset.label, 12, palette.muted)
                }
                Symbol(if (expanded) Glyph.Down else Glyph.Next)
            }
            if (expanded) PresetPanel(s.preset) { vm.save(s.copy(preset = it)) }
            HorizontalDivider(color = palette.line)
            Label("全屏缩放", 12, palette.sub)
            Segments(ScaleMode.entries, s.scale, title = { it.title }) { vm.save(s.copy(scale = it)) }
            Label("默认性能角标", 12, palette.sub)
            Segments(HudStyle.entries, s.preset.hud, title = { it.title }) { vm.save(s.copy(preset = s.preset.copy(hud = it))) }
            Toggle("会话中保持常亮", s.stayAwake) { vm.save(s.copy(stayAwake = it)) }
            Toggle("MediaCodec 优先硬件解码", s.hardwareVideo) { vm.save(s.copy(hardwareVideo = it)) }
        }
        Block { NetworkSimPanel(vm.ggyc.session.networkSim, vm.ggyc.session::simulate) }
        Label("安全与信任", 15, bold = true)
        Block {
            Label("无操作自动断开", 12, palette.sub)
            Segments(listOf(0, 5, 15, 30, 60), s.idleMinutes, title = { if (it == 0) "关闭" else "${it}分" }) {
                vm.save(s.copy(idleMinutes = it))
            }
            Label("离开会话、进入画中画或收起键盘会自动释放所有按键。", 12, palette.muted, lines = 3)
            HorizontalDivider(color = palette.line)
            Label("已信任设备 · ${vm.devices.size}", bold = true)
            vm.devices.forEach { d ->
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Label(d.name, modifier = Modifier.weight(1f))
                    Action("移除", color = palette.rose, compact = true) { vm.unpair = d }
                }
            }
        }
        Label("关于与日志", 15, bold = true)
        Block {
            SettingLink(Glyph.Refresh, if (checking) "正在检查…" else "检查更新", "v${BuildConfig.VERSION_NAME} (${BuildConfig.VERSION_CODE})") {
                if (!checking) scope.launch {
                    checking = true
                    attempt({ version = "检查失败，请稍后重试" }) {
                        val latest = checkApkRelease()
                        version = when {
                            latest == null -> "暂未发布 Android 安装包"
                            latest.removePrefix("v") == BuildConfig.VERSION_NAME -> "已是当前版本"
                            else -> "最近发布的 Android 版本 · $latest"
                        }
                    }
                    checking = false
                }
            }
            if (version.isNotEmpty()) {
                Label(version, 12, palette.sub, lines = 3)
                Action("查看发布页", background = palette.selected, compact = true) { open("$repo/releases") }
            }
            SettingLink(Glyph.Export, "分享本次诊断日志") { vm.ggyc.exportLog(context) }
            SettingLink(Glyph.Shield, "开源许可", "GPL-3.0-or-later") { open("$repo/blob/master/LICENSE") }
            SettingLink(Glyph.Link, "项目源码") { open(repo) }
        }
    }
}

@Composable
private fun SettingLink(icon: Glyph, text: String, value: String = "", onclick: () -> Unit) {
    Row(
        Modifier.fillMaxWidth().clip(ButtonShape).clickable(onClick = onclick).heightIn(min = 48.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Symbol(icon, size = 18.dp)
        Label(text, modifier = Modifier.weight(1f))
        Label(value, 12, palette.muted)
        Symbol(Glyph.Next, size = 15.dp)
    }
}

// 桌面安装包和构建依赖也在同一项目发布，仅对用户主动检查的 Android 包给出结果。
private suspend fun checkApkRelease(): String? = withContext(Dispatchers.IO) {
    val connection = URL("https://api.github.com/repos/MarushiruDonato/GGYC/releases?per_page=20")
        .openConnection() as HttpURLConnection
    try {
        connection.connectTimeout = 8000
        connection.readTimeout = 8000
        val releases = JSONArray(connection.inputStream.bufferedReader().use { it.readText() })
        releases.objects().firstOrNull { release ->
            !release.optBoolean("draft") && !release.optBoolean("prerelease") &&
                release.optJSONArray("assets").objects().any { it.text("name").endsWith(".apk", true) }
        }?.text("tag_name")
    } finally {
        connection.disconnect()
    }
}
