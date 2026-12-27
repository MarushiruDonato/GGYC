package io.ggyc.android

import androidx.activity.compose.BackHandler
import androidx.activity.compose.LocalActivity
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat

internal val Side.accent get() = if (this == Side.Remote) Violet else Cyan

/** 横放的手机。宽度够并排，高度却只放得下几行文件，其余部分都要省着用。竖屏分屏时又矮又窄，不算。 */
private val SHORT = 480.dp
private val SHORT_WIDTH = 520.dp

/** 手机上左右切换两端，宽度够时并排。队列贴在底边，手机横放时收进顶栏。 */
@Composable
internal fun FilesPage(files: FilesController, pickers: Pickers, leave: () -> Unit) {
    val device = files.device?.name.orEmpty()
    BoxWithConstraints(
        Modifier.fillMaxSize().background(palette.canvas)
            .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Horizontal)),
    ) {
        val phone = LocalConfiguration.current.smallestScreenWidthDp < 600
        val short = phone && maxHeight < SHORT && maxWidth >= SHORT_WIDTH
        val wide = maxWidth >= 600.dp || short
        val choosing = !wide && files.pane(files.side).chosen.isNotEmpty()
        val working = files.work?.takeIf { !wide && !choosing }
        val storage = Storage.deviceLabel(LocalContext.current)
        if (short) HideStatusBar()
        BackHandler { if (!files.stepBack(wide)) leave() }
        Box(Modifier.align(Alignment.BottomEnd).padding(end = 24.dp, bottom = 110.dp)) { PixelLogo(58.dp, .11f) }
        Column(Modifier.fillMaxSize()) {
            TopBar(files, device, storage.removeSuffix("存储"), wide, short, leave)
            if (short) {
                Row(
                    Modifier.weight(1f).imePadding().navigationBarsPadding().padding(8.dp, 6.dp, 8.dp, 4.dp),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    listOf(Side.Local, Side.Remote).forEach { ShortPanel(files, it, pickers, Modifier.weight(1f)) }
                }
            } else if (wide) {
                Row(
                    Modifier.weight(1f).imePadding().padding(12.dp, 12.dp, 12.dp, 0.dp),
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    listOf(Side.Local to "本机 · $storage", Side.Remote to "远端 · $device").forEach { (side, title) ->
                        FilePanel(files, side, title, pickers, Modifier.weight(1f))
                    }
                }
                Spacer(Modifier.navigationBarsPadding().height(PEEK + 8.dp))
            } else {
                Column(Modifier.weight(1f).imePadding()) {
                    Segments(
                        Side.entries, files.side, Modifier.padding(12.dp, 10.dp, 12.dp, 0.dp),
                        title = { if (it == Side.Remote) "远端 · $device" else "本机 · $storage" }, dot = { it.accent },
                    ) { files.side = it }
                    FileBrowser(files, files.side, pickers)
                }
                if (working != null) WorkBar(files, working, Modifier.padding(12.dp, 6.dp))
                if (!choosing) Spacer(Modifier.navigationBarsPadding().height(PEEK))
                else SelectionDock(files, files.side, Modifier.padding(12.dp, 6.dp, 12.dp, 10.dp).navigationBarsPadding())
            }
        }
        // 多选时手机底部让给操作坞
        QueueDrawer(files, wide, peek = !choosing && !short)
        Message(files.message, Modifier.align(Alignment.BottomCenter).navigationBarsPadding()
            .padding(16.dp, 0.dp, 16.dp, if (short) 14.dp else if (choosing) 108.dp else if (working != null) 138.dp else 78.dp))
    }
    files.queue.conflict?.let { ConflictDialog(files, it) }
    when (val ask = files.ask) {
        is Ask.Rename -> RenameDialog(files, ask)
        is Ask.Delete -> DeleteDialog(files, ask, device)
        null -> {}
    }
}

@Composable
private fun HideStatusBar() {
    val view = LocalView.current
    val window = LocalActivity.current?.window ?: return
    DisposableEffect(window) {
        val bars = WindowCompat.getInsetsController(window, view)
        bars.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        bars.hide(WindowInsetsCompat.Type.statusBars())
        onDispose { bars.show(WindowInsetsCompat.Type.statusBars()) }
    }
}

@Composable
private fun TopBar(files: FilesController, device: String, own: String, wide: Boolean, short: Boolean, leave: () -> Unit) {
    Column(Modifier.background(palette.glass).statusBarsPadding()) {
        if (short) Row(
            Modifier.fillMaxWidth().height(42.dp).padding(start = 4.dp, end = 12.dp),
            verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Tool(Glyph.Back, "返回", background = Color.Transparent, tint = palette.ink, compact = true, onClick = leave)
            Label("文件传输", 15, bold = true)
            Row(
                Modifier.weight(1f), verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.CenterHorizontally),
            ) {
                Label(own, 13, bold = true)
                BridgePixels()
                Label(device, 13, bold = true, modifier = Modifier.weight(1f, false))
                LinkPill(files)
            }
            QueuePill(files)
        } else Box(Modifier.fillMaxWidth().height(50.dp).padding(start = 4.dp, end = 12.dp)) {
            Row(Modifier.align(Alignment.CenterStart), verticalAlignment = Alignment.CenterVertically) {
                Tool(Glyph.Back, "返回", background = Color.Transparent, tint = palette.ink, onClick = leave)
                Column(verticalArrangement = Arrangement.spacedBy(1.dp)) {
                    Label("文件传输", 16, bold = true)
                    Accent()
                }
            }
            if (wide) Row(
                Modifier.align(Alignment.Center).padding(horizontal = 120.dp),
                verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Label(own, 13, bold = true)
                BridgePixels()
                Label(device, 13, bold = true, modifier = Modifier.weight(1f, false))
                LinkPill(files)
            } else Box(Modifier.align(Alignment.CenterEnd)) { LinkPill(files) }
        }
        HorizontalDivider(color = palette.line)
    }
}

@Composable
private fun LinkPill(files: FilesController) {
    val queue = files.queue
    val speeds = listOfNotNull(
        queue.down.takeIf { it > 0 }?.let { "↓ ${it.sizeText()}/s" }, queue.up.takeIf { it > 0 }?.let { "↑ ${it.sizeText()}/s" },
    )
    val (text, color) = when (files.link) {
        is FileLink.Connecting -> "正在连接" to palette.blue
        is FileLink.Lost -> "连接中断" to palette.rose
        FileLink.Connected -> if (speeds.isEmpty()) "已连接" to palette.successText else speeds.joinToString("  ") to palette.blue
    }
    val lost = files.link is FileLink.Lost
    Row(
        Modifier.clip(CircleShape).background(color.copy(.1f))
            .clickable(enabled = lost, onClickLabel = "重新连接", role = Role.Button) { files.reconnect() }
            .padding(horizontal = 10.dp, vertical = 5.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Dot(color)
        Label(text, 12, color, bold = lost)
    }
}

@Composable
private fun Message(text: String, modifier: Modifier) {
    // 淡出时仍显示原来的字
    var last by remember { mutableStateOf("") }
    if (text.isNotEmpty()) last = text
    AnimatedVisibility(text.isNotEmpty(), modifier, enter = fadeIn(), exit = fadeOut()) {
        Label(
            last, 13, Color.White, lines = 4,
            modifier = Modifier.background(Color(0xF227272A), ButtonShape).padding(14.dp, 9.dp)
                .semantics { liveRegion = LiveRegionMode.Polite },
        )
    }
}

@Composable
internal fun SelectionDock(files: FilesController, side: Side, modifier: Modifier = Modifier, short: Boolean = false) {
    val pane = files.pane(side)
    val chosen = pane.chosen
    val target = files.other(side)
    val size = chosen.filter { !it.dir }.sumOf { it.size }
    val place = target.path?.let { files.paths(target.side).leaf(it) }
    Row(
        modifier.fillMaxWidth().then(if (short) Modifier.heightIn(min = 42.dp) else Modifier)
            .background(palette.canvas, CardShape).border(1.5.dp, palette.blue, CardShape)
            .padding(start = 14.dp, end = if (short) 3.dp else 10.dp, top = if (short) 0.dp else 6.dp, bottom = if (short) 0.dp else 6.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Column(Modifier.weight(1f)) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(7.dp)) {
                Dot(palette.blue)
                Label("已选 ${chosen.size} 项" + if (size > 0) " · ${size.sizeText()}" else "", 13, bold = true)
            }
            Label(
                (if (target.side == Side.Local) "→ 本机 " else "→ 远端 ") + (place ?: "未选择文件夹"), 12, palette.sub,
            )
        }
        Action("取消", background = Color.Transparent, color = palette.sub, compact = true) { pane.selected = emptySet() }
        Action(if (side == Side.Local) "发送" else "下载", primary = true, compact = true) { files.transfer(side, chosen) }
    }
}

/** 正在复制、删除时的进度。 */
@Composable
internal fun WorkBar(files: FilesController, work: Work, modifier: Modifier = Modifier) {
    Row(
        modifier.fillMaxWidth().heightIn(min = 52.dp).background(palette.canvas, CardShape).border(1.dp, palette.line, CardShape)
            .padding(start = 14.dp, end = 6.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp)
        Label(work.label, 13, modifier = Modifier.weight(1f))
        if (work.stoppable) Action("停止", background = Color.Transparent, color = palette.sub, compact = true, onClick = files::stopWork)
    }
}

@Composable
internal fun Check(checked: Boolean, label: String, modifier: Modifier = Modifier, change: (Boolean) -> Unit) {
    Box(
        modifier.size(40.dp).clip(ButtonShape).toggleable(checked, role = Role.Checkbox, onValueChange = change)
            .semantics { contentDescription = label },
        contentAlignment = Alignment.Center,
    ) { CheckMark(checked) }
}

@Composable
internal fun CheckMark(checked: Boolean) {
    val shape = RoundedCornerShape(5.dp)
    Box(
        Modifier.size(18.dp).background(if (checked) palette.blue else Color.Transparent, shape)
            .border(1.6.dp, if (checked) palette.blue else palette.muted, shape),
        contentAlignment = Alignment.Center,
    ) { if (checked) Symbol(Glyph.Check, Color.White, 13.dp) }
}

@Composable
private fun Card(dismiss: () -> Unit, content: @Composable ColumnScope.() -> Unit) {
    Dialog(onDismissRequest = dismiss) {
        Column(
            Modifier.widthIn(max = 420.dp).background(palette.canvas, RoundedCornerShape(20.dp))
                .border(1.dp, palette.line, RoundedCornerShape(20.dp)).verticalScroll(rememberScrollState()).padding(18.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp), content = content,
        )
    }
}

@Composable
private fun ConflictDialog(files: FilesController, conflict: Conflict) {
    var always by remember(conflict.id) { mutableStateOf(false) }
    val skip = { files.resolve(conflict, "skip", false) }
    Card(skip) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                Label("目标目录已有同名文件", 16, bold = true)
                Accent()
            }
            Tool(Glyph.Close, "跳过并关闭", background = Color.Transparent, onClick = skip)
        }
        Block(padding = 12.dp) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                KindIcon(fileKind(conflict.rel), 18.dp)
                Label(conflict.rel.replace('\\', '/'), 13, lines = 3)
            }
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Stamp(if (conflict.upload) "本机源文件" else "远端源文件", conflict.source, Modifier.weight(1f))
                Stamp("目标已有文件", conflict.existing, Modifier.weight(1f))
            }
        }
        Row(
            Modifier.fillMaxWidth().heightIn(min = 44.dp).toggleable(always, role = Role.Checkbox) { always = it },
            verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(9.dp),
        ) {
            CheckMark(always)
            Label("本次会话均按此方式处理", 13, palette.sub)
        }
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Action("跳过", Modifier.weight(1f), compact = true) { files.resolve(conflict, "skip", always) }
            Action("保留两者", Modifier.weight(1f), compact = true) { files.resolve(conflict, "keep_both", always) }
            Action("覆盖文件", Modifier.weight(1f), primary = true, compact = true) { files.resolve(conflict, "overwrite", always) }
        }
    }
}

@Composable
private fun Stamp(title: String, stamp: FileStamp, modifier: Modifier) {
    Column(modifier.background(palette.selected, ButtonShape).padding(10.dp, 8.dp)) {
        Label(title, 11, palette.muted)
        Label(stamp.size.sizeText(), 13, bold = true)
        Label(stamp.mtime.fileTime(), 11, palette.sub)
    }
}

@Composable
private fun RenameDialog(files: FilesController, ask: Ask.Rename) {
    var name by remember(ask) { mutableStateOf(ask.item.name) }
    Card(files::dismiss) {
        Label("重命名", 16, bold = true)
        Accent()
        Row(
            Modifier.fillMaxWidth().heightIn(min = 46.dp).border(1.dp, palette.blue.copy(.5f), ButtonShape).padding(horizontal = 12.dp),
            verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(9.dp),
        ) {
            KindIcon(ask.item.kind(), 18.dp)
            Field(
                TextFieldValue(ask.item.name, TextRange(0, ask.item.stem())), "新名称", Modifier.weight(1f),
                { name = it.text }, files::dismiss,
            ) { files.rename(ask, name) }
        }
        // 弹窗会挡住底部的提示，名字的问题直接写在这里
        val problem = nameProblem(name).takeIf { name != ask.item.name }
        if (problem != null) Label(problem, 12, palette.rose, lines = 2)
        else if (files.message.isNotEmpty()) Label(files.message, 12, palette.rose, lines = 3)
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Action("取消", Modifier.weight(1f), onClick = files::dismiss)
            Action("确定", Modifier.weight(1f), primary = true, enabled = problem == null) { files.rename(ask, name) }
        }
    }
}

@Composable
private fun DeleteDialog(files: FilesController, ask: Ask.Delete, device: String) {
    val items = ask.items
    val single = items.singleOrNull()
    Card(files::dismiss) {
        Label(
            when {
                single == null -> "确认删除这 ${items.size} 个项目？"
                single.dir -> "确认删除此文件夹？"
                else -> "确认删除此文件？"
            }, 16, bold = true,
        )
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(7.dp)) {
            Dot(ask.side.accent)
            Label(if (ask.side == Side.Local) "本机" else "远端 · $device", 13, bold = true, modifier = Modifier.weight(1f, false))
            Label(files.paths(ask.side).leaf(ask.dir), 12, palette.sub, modifier = Modifier.weight(1f, false))
        }
        Block(padding = 12.dp, gap = 8.dp) {
            items.take(3).forEach {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    KindIcon(it.kind(), 18.dp)
                    Label(it.name, 13, modifier = Modifier.weight(1f))
                    Label(if (it.dir) "文件夹" else it.size.sizeText(), 12, palette.muted)
                }
            }
            if (items.size > 3) Label("等共 ${items.size} 项", 12, palette.muted)
        }
        if (items.any { it.dir }) Label("包含文件夹，里面的所有文件也会一并删除。", 13, palette.amber, lines = 2)
        Label("删除后不能恢复，也不进回收站。", 13, palette.sub, lines = 2)
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Action("取消", Modifier.weight(1f), onClick = files::dismiss)
            Action("确认删除", Modifier.weight(1f), color = Color.White, background = palette.rose) { files.delete(ask) }
        }
    }
}

@Composable
internal fun LeaveDialog(count: Int, work: Work?, stay: () -> Unit, close: () -> Unit) {
    Card(stay) {
        Label("关闭文件传输", 16, bold = true)
        Accent()
        Label(
            if (work != null) work.label + if (work.stoppable) "关闭后会停下，已经复制好的留着。" else "关闭后不再等待结果。"
            else if (count == 0) "任务都已经完成了。" else "还有 $count 个任务没传完，关闭后会暂停，下次打开可以继续。只是切到别的应用时会接着传。",
            13, palette.sub, lines = 5,
        )
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Action("继续传输", Modifier.weight(1f), onClick = stay)
            Action("暂停并关闭", Modifier.weight(1f), primary = true, onClick = close)
        }
    }
}
