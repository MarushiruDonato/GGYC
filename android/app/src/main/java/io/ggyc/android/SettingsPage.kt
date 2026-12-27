package io.ggyc.android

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

@Composable
internal fun SettingsPage(vm: MainModel) {
    val context = LocalContext.current
    val s = vm.settings
    var expanded by remember { mutableStateOf(false) }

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
            UpdateSettings(vm.ggyc.updates, s.updates) { vm.save(s.copy(updates = it)) }
            HorizontalDivider(color = palette.line)
            SettingLink(Glyph.Export, "分享本次诊断日志") { vm.ggyc.exportLog(context) }
            SettingLink(Glyph.Shield, "开源许可", "GPL-3.0-or-later") { context.browse("$REPO/blob/master/LICENSE") }
            SettingLink(Glyph.Link, "项目源码") { context.browse(REPO) }
        }
    }
}

@Composable
internal fun SettingLink(icon: Glyph, text: String, value: String = "", onclick: () -> Unit) {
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
