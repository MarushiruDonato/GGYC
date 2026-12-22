package io.ggyc.android

import android.content.ClipboardManager
import android.content.Context
import android.os.SystemClock
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.OffsetMapping
import androidx.compose.ui.text.input.TransformedText
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

@Composable
internal fun Connections(vm: MainModel) {
    val scope = rememberCoroutineScope()
    Column(
        Modifier.fillMaxSize().imePadding().verticalScroll(rememberScrollState()).padding(16.dp, 10.dp, 16.dp, 32.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        Heading("连接与协助") {
            if (!vm.temp) Tool(Glyph.Refresh, "刷新局域网") { scope.launch { vm.discover() } }
        }
        ActiveSession(vm)
        Segments(listOf(false, true), vm.temp, title = { if (it) "临时连接" else "局域网" }) { vm.temp = it }
        if (vm.temp) Temporary() else Lan(vm)
        HorizontalDivider(color = palette.line)
        Label("默认连接预设", 12, palette.muted)
        Row(
            Modifier.fillMaxWidth().clip(CardShape).background(palette.block)
                .clickable { vm.tab = Tab.Settings }.padding(14.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Label(vm.settings.preset.label, 13, mono = true, modifier = Modifier.weight(1f))
            Symbol(Glyph.Next, size = 16.dp)
        }
    }
}

@Composable
private fun Lan(vm: MainModel) {
    val connect = LocalConnect.current
    var manual by remember { mutableStateOf(false) }
    var addr by remember { mutableStateOf("") }
    var selected by remember { mutableStateOf<Host?>(null) }
    if (vm.scanError.isNotEmpty()) Note(vm.scanError, palette.rose)
    if (vm.hosts.isEmpty()) {
        EmptyHint(Glyph.Share, if (vm.scanning) "正在查找电脑…" else "暂未发现电脑", "请连接同一局域网，并在电脑上开启「允许被控」。")
    } else {
        Label("附近的电脑 · ${vm.hosts.size}", 12, palette.muted, true)
        vm.hosts.forEach { host ->
            Row(
                Modifier.fillMaxWidth().clip(CardShape).background(palette.block)
                    .clickable { selected = host }.padding(10.dp),
                verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(9.dp),
            ) {
                Box(Modifier.size(38.dp).background(palette.selected, ButtonShape), contentAlignment = Alignment.Center) {
                    Symbol(Glyph.Monitor)
                }
                Column(Modifier.weight(1f)) {
                    Label(host.name, 15, bold = true)
                    Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                        host.platform?.let { Label(it.label, 12, palette.sub) }
                        Label(host.addr.removeSuffix(":50680"), 12, palette.muted, mono = true)
                    }
                }
                if (vm.devices.any { it.id == host.id }) {
                    val status = vm.presence(host.id)
                    if (status.pairingNotice != null) Tag(status.label, palette.warnText)
                    else Tag("已配对", palette.successText)
                }
                Tool(Glyph.Pointer, "连接 ${host.name}", background = palette.blue, tint = Color.White) {
                    connect(Target(host.name, host.id, host.addr), false)
                }
            }
        }
    }
    selected?.let { host ->
        val target = Target(host.name, host.id, host.addr)
        AlertDialog(
            onDismissRequest = { selected = null },
            title = { Label(host.name, 19, bold = true) },
            text = { Label("${host.addr} · ${host.id.shortId()}", mono = true, lines = 3) },
            confirmButton = { Action("远程控制", primary = true) { selected = null; connect(target, false) } },
            dismissButton = { Action("仅观看") { selected = null; connect(target, true) } },
        )
    }
    Row(
        Modifier.fillMaxWidth().clip(ButtonShape).clickable { manual = !manual }.heightIn(min = 48.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(9.dp),
    ) {
        Symbol(Glyph.Link)
        Label("手动输入 IP", 14, bold = true, modifier = Modifier.weight(1f))
        Symbol(if (manual) Glyph.Down else Glyph.Next, size = 17.dp)
    }
    if (manual) {
        OutlinedTextField(
            addr, { addr = it.trim() }, Modifier.fillMaxWidth(), singleLine = true, shape = ButtonShape,
            textStyle = TextStyle(fontFamily = FontFamily.Monospace, fontSize = 15.sp),
            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri),
            placeholder = { Label("192.168.1.10 或 [IPv6]:50680", 13, palette.muted, mono = true) },
        )
        Note("默认端口 50680。手填地址无法事先核对设备 ID，连接前请确认电脑身份。", palette.warnText)
        Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
            Action("远程控制", Modifier.weight(1f), Glyph.Pointer, primary = true, enabled = addr.isNotBlank()) {
                connect(Target(addr, addr = addr), false)
            }
            Action("仅观看", Modifier.weight(1f), Glyph.Eye, enabled = addr.isNotBlank()) {
                connect(Target(addr, addr = addr), true)
            }
        }
    }
}

@Composable
private fun Temporary() {
    val connect = LocalConnect.current
    var code by remember { mutableStateOf("") }
    var watch by remember { mutableStateOf(false) }
    val context = LocalContext.current
    val focused = LocalWindowInfo.current.isWindowFocused
    var clipboard by remember { mutableStateOf<String?>(null) }
    LaunchedEffect(focused) {
        if (!focused) return@LaunchedEffect
        val clip = context.getSystemService(ClipboardManager::class.java).primaryClip
        val text = if (clip?.itemCount == 1) clip.getItemAt(0).text?.toString() else null
        clipboard = text?.let(::normalizeCode)?.takeIf { it.length == 8 }
    }
    Block {
        Label("输入临时连接码", 16, bold = true)
        Label("请对方打开 GG远程的「本机」页，提供 8 位临时码。", 13, palette.sub, lines = 3)
        CodeInput(code, { code = it })
        if (clipboard != null && code.isBlank()) {
            TextButton(onClick = { code = clipboard.orEmpty(); clipboard = null }) {
                Text("填入剪贴板中的 8 位短码")
            }
        }
        Toggle("仅观看", watch) { watch = it }
        Action("发起临时连接", Modifier.fillMaxWidth(), Glyph.Ticket, true, enabled = normalizeCode(code)?.length == 8) {
            connect(Target("临时连接", code = code), watch)
            code = ""
            clipboard = null
        }
    }
    Note("临时连接不会保存设备。若对方开启确认，需要在 30 秒内允许。")
}

/** 分隔符只参与显示，光标与删除均按原始八位短码计算。 */
internal object GroupCode : VisualTransformation {
    override fun filter(text: AnnotatedString): TransformedText {
        if (text.length <= 4) return TransformedText(text, OffsetMapping.Identity)
        val mapping = object : OffsetMapping {
            override fun originalToTransformed(offset: Int) = if (offset <= 4) offset else offset + 1
            override fun transformedToOriginal(offset: Int) = if (offset <= 4) offset else offset - 1
        }
        return TransformedText(AnnotatedString(text.text.groupedCode()), mapping)
    }
}

@Composable
private fun CodeInput(code: String, change: (String) -> Unit, enabled: Boolean = true) {
    val error = normalizeCode(code) == null
    OutlinedTextField(
        code,
        { value ->
            // 粘贴整段非法文本时禁用提交，不能沿用原来填好的号码。
            change(normalizeCode(value) ?: value.takeIf { it.length <= 32 }.orEmpty())
        },
        Modifier.fillMaxWidth(), enabled = enabled, singleLine = true, shape = ButtonShape,
        textStyle = TextStyle(fontSize = 22.sp, letterSpacing = 2.sp, fontFamily = FontFamily.Monospace),
        keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Characters, autoCorrectEnabled = false, keyboardType = KeyboardType.Ascii),
        placeholder = { Label("XXXX-XXXX", 20, palette.muted, mono = true) },
        visualTransformation = if (error) VisualTransformation.None else GroupCode,
        isError = error,
    )
    if (error) Label("请输入有效的 8 位短码", 12, palette.rose)
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun PairSheet(vm: MainModel, state: PairState) {
    val context = LocalContext.current
    var typed by remember { mutableStateOf("") }
    var seconds by remember(state.expires) { mutableLongStateOf(0L) }
    LaunchedEffect(state.expires) {
        do {
            seconds = ((state.expires - SystemClock.elapsedRealtime() + 999) / 1000).coerceAtLeast(0)
            delay(500)
        } while (seconds > 0)
    }
    ModalBottomSheet(
        onDismissRequest = vm::hidePair,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        containerColor = palette.canvas.copy(.98f), shape = RoundedCornerShape(topStart = 24.dp, topEnd = 24.dp),
        scrimColor = Color.Black.copy(.25f),
    ) {
        Column(
            Modifier.fillMaxWidth().imePadding().verticalScroll(rememberScrollState()).padding(20.dp, 0.dp, 20.dp, 24.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Label("添加设备", 20, bold = true)
                    Accent()
                }
                BridgePixels()
                Spacer(Modifier.weight(1f))
                Tool(Glyph.Close, "关闭配对", onClick = vm::hidePair)
            }
            Segments(listOf(true, false), state.local, title = { if (it) "本机配对码" else "输入对方配对码" }) {
                if (it != state.local) vm.showPair(it)
            }
            if (state.local) {
                Box(Modifier.fillMaxWidth().background(palette.block, CardShape).padding(10.dp)) {
                    Corner(Modifier.align(Alignment.TopEnd))
                    Column(
                        Modifier.fillMaxWidth().padding(vertical = 13.dp), horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Label(if (seconds > 0) state.code else "····-····", 29, bold = true, mono = true)
                        Label(if (seconds > 0) "${seconds.durationText()} 后过期，到时自动换码" else "仅向信任的设备提供配对码", 12, palette.muted)
                    }
                }
                if (state.text.isNotEmpty()) Note(state.text, if (state.error) palette.rose else palette.successText)
                Row(horizontalArrangement = Arrangement.spacedBy(9.dp)) {
                    Action("重新生成", Modifier.weight(1f), enabled = !state.busy) { vm.startPair(null) }
                    Action("复制配对码", Modifier.weight(1.35f), Glyph.Copy, primary = true, enabled = seconds > 0) {
                        context.copyText(state.code, sensitive = true)
                    }
                }
            } else {
                CodeInput(typed, { typed = it }, !state.busy)
                if (state.text.isNotBlank()) Note(state.text, if (state.error) palette.rose else palette.sub)
                Action("确认配对", Modifier.fillMaxWidth(), Glyph.Link, true, enabled = normalizeCode(typed)?.length == 8 && !state.busy) {
                    vm.startPair(typed)
                }
            }
            Row(Modifier.align(Alignment.CenterHorizontally), horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
                Symbol(Glyph.Scan, palette.muted, 16.dp)
                Label("扫码配对将在电脑端支持二维码后开放", 12, palette.muted, lines = 2)
            }
        }
    }
}

@Composable
internal fun RenameDialog(vm: MainModel, device: Device) {
    var name by remember(device) { mutableStateOf(device.name) }
    AlertDialog(
        onDismissRequest = { vm.rename = null },
        title = { Text(if (device.id == vm.selfId) "本机名称" else "修改设备名") },
        text = { OutlinedTextField(name, { if (it.length <= 48) name = it }, singleLine = true, shape = ButtonShape) },
        confirmButton = {
            TextButton(onClick = { vm.changeName(device, name.trim()); vm.rename = null }, enabled = name.isNotBlank()) { Text("保存") }
        },
        dismissButton = { TextButton(onClick = { vm.rename = null }) { Text("取消") } },
    )
}
