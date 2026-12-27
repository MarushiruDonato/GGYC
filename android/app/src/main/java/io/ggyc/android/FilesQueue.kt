package io.ggyc.android

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.detectVerticalDragGestures
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.HorizontalDivider
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp

/** 半收起时露出的高度，不含系统手势条。 */
internal val PEEK = 54.dp

private val QueueTone.accent: Color
    @Composable get() = when (this) {
        QueueTone.Active -> palette.blue
        QueueTone.Broken -> palette.rose
        QueueTone.Paused -> palette.warnText
        QueueTone.Done -> palette.successText
        QueueTone.Idle -> palette.muted
    }

/** 贴在底边的传输队列：收起时只有一行概要，轻点或上拖展开。 */
@Composable
internal fun BoxScope.QueueDrawer(files: FilesController, wide: Boolean, peek: Boolean) {
    val place = Modifier.align(if (wide) Alignment.BottomEnd else Alignment.BottomCenter)
        .then(if (wide) Modifier.padding(end = 16.dp) else Modifier)
    if (peek) Peek(files, wide, place)
    AnimatedVisibility(files.expanded, Modifier.matchParentSize(), enter = fadeIn(), exit = fadeOut()) {
        Box(Modifier.fillMaxSize().background(Color.Black.copy(if (wide) .12f else .4f))
            .pointerInput(Unit) { detectTapGestures { files.expanded = false } })
    }
    AnimatedVisibility(files.expanded, place, enter = slideInVertically { it }, exit = slideOutVertically { it }) {
        QueueSheet(files, wide)
    }
}

/** 向一个方向拖过 [distance] 就触发一次，up 为向上。 */
private fun Modifier.dragPast(distance: Dp, up: Boolean, act: () -> Unit) = pointerInput(up) {
    var moved = 0f
    detectVerticalDragGestures(onDragStart = { moved = 0f }) { change, delta ->
        change.consume()
        val before = moved
        moved += if (up) -delta else delta
        if (before < distance.toPx() && moved >= distance.toPx()) act()
    }
}

@Composable
private fun Handle() = Box(Modifier.size(34.dp, 4.dp).background(palette.muted.copy(.35f), RoundedCornerShape(2.dp)))

/** 贴底的面板只在上边和两侧有描边。 */
@Composable
private fun Modifier.sheet(shape: Shape, tint: Color?) = clip(shape).background(palette.canvas).then(
    if (tint == null) Modifier.background(palette.block)
    else Modifier.background(Brush.verticalGradient(listOf(tint.copy(.05f), tint.copy(.13f))))
).border(1.dp, tint?.copy(.4f) ?: palette.line, shape)

@Composable
private fun Peek(files: FilesController, wide: Boolean, modifier: Modifier) {
    val (tone, text) = files.queue.summary
    val shape = if (wide) RoundedCornerShape(16.dp, 16.dp) else RoundedCornerShape(22.dp, 22.dp)
    val neutral = tone == QueueTone.Done || tone == QueueTone.Idle
    Box(
        modifier.then(if (wide) Modifier.width(340.dp) else Modifier.fillMaxWidth())
            .sheet(shape, if (neutral) null else tone.accent)
            .dragPast(20.dp, up = true) { files.expanded = true }
            .clickable(onClickLabel = "展开传输队列", role = Role.Button) { files.expanded = true }
            .navigationBarsPadding().height(PEEK),
    ) {
        Box(Modifier.align(Alignment.TopCenter).padding(top = 7.dp)) { Handle() }
        Row(
            Modifier.fillMaxSize().padding(start = 18.dp, end = 16.dp, top = 8.dp), verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Dot(tone.accent)
            Label("传输队列", 14, bold = true, modifier = Modifier.weight(1f))
            Label(text, 13, tone.accent, bold = true)
            Symbol(Glyph.Up, palette.muted, 14.dp)
        }
    }
}

/** 手机横放时底边让给文件列表，概要放进顶栏。 */
@Composable
internal fun QueuePill(files: FilesController) {
    val (tone, text) = files.queue.summary
    Row(
        Modifier.height(30.dp).clip(CircleShape).background(tone.accent.copy(.1f))
            .clickable(onClickLabel = "展开传输队列", role = Role.Button) { files.expanded = true }.padding(horizontal = 10.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Dot(tone.accent)
        Label("队列", 12, bold = true)
        Label(text, 12, tone.accent)
        Symbol(Glyph.Up, palette.muted, 12.dp)
    }
}

private enum class Show { All, Open, Finished }

@Composable
private fun QueueSheet(files: FilesController, wide: Boolean) {
    val queue = files.queue
    var show by remember { mutableStateOf(Show.All) }
    val radius = if (wide) 20.dp else 24.dp
    val shape = RoundedCornerShape(radius, radius)
    BoxWithConstraints(Modifier.then(if (wide) Modifier.width(440.dp) else Modifier.fillMaxWidth()).statusBarsPadding()) {
        Column(
            Modifier.fillMaxWidth().heightIn(max = maxHeight * if (maxHeight < 480.dp) .96f else .82f).clip(shape).background(palette.canvas).border(1.dp, palette.line, shape)
                // 面板里的空白处不能点到后面的遮罩
                .pointerInput(Unit) { detectTapGestures { } },
        ) {
            Column(
                Modifier.fillMaxWidth().dragPast(36.dp, up = false) { files.expanded = false },
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                Spacer(Modifier.height(8.dp))
                Handle()
                Row(Modifier.fillMaxWidth().padding(16.dp, 10.dp, 12.dp, 10.dp), verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.padding(end = 14.dp), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                        Label("传输队列", 16, bold = true)
                        Accent()
                    }
                    Segments(Show.entries, show, Modifier.weight(1f), title = {
                        when (it) {
                            Show.All -> "全部"
                            Show.Open -> "进行中" + if (queue.unfinished > 0) " ${queue.unfinished}" else ""
                            Show.Finished -> "已完成"
                        }
                    }) { show = it }
                }
            }
            HorizontalDivider(color = palette.line)
            val tasks = queue.ordered.filter { show == Show.All || it.phase.finished == (show == Show.Finished) }
            // 新任务排在前面，加进来时要看得到
            val list = rememberLazyListState()
            val newest = queue.tasks.maxOfOrNull { it.id }
            LaunchedEffect(newest) { list.requestScrollToItem(0) }
            LazyColumn(Modifier.weight(1f, fill = false).fillMaxWidth().heightIn(min = 150.dp), state = list) {
                if (tasks.isEmpty()) item {
                    Box(Modifier.fillMaxWidth().height(150.dp), contentAlignment = Alignment.Center) { Label("暂无任务", 13, palette.muted) }
                }
                items(tasks, key = { it.id }) { task ->
                    if (task.phase.finished) FinishedRow(files, task) else OpenRow(files, task)
                    HorizontalDivider(color = palette.line)
                }
            }
            HorizontalDivider(color = palette.line)
            Column(
                Modifier.fillMaxWidth().background(palette.block).navigationBarsPadding().padding(16.dp, 10.dp),
                verticalArrangement = Arrangement.spacedBy(9.dp),
            ) {
                Label("已传输 ${queue.filesDone} 个文件", 12, palette.sub)
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    val each = Modifier.weight(1f)
                    Solid("全部暂停", each, queue.tasks.any { it.phase.pausable }) { files.pause() }
                    Solid("全部继续", each, queue.tasks.any { it.phase.resumable }, palette.blue, tinted = true) { files.resume() }
                    Solid("全部取消", each, queue.unfinished > 0) { files.cancel() }
                    Solid("清除完结", each, queue.tasks.any { it.phase.finished }, palette.rose) { files.remove() }
                }
            }
        }
    }
}

/** 带描边的实体按钮。看上去 34dp 高，热区补足到 44dp。 */
@Composable
private fun Solid(
    text: String, modifier: Modifier, enabled: Boolean, color: Color = palette.ink, tinted: Boolean = false, onClick: () -> Unit,
) {
    Box(
        modifier.height(44.dp).clickable(enabled = enabled, role = Role.Button, onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        val back = if (!enabled) palette.track else if (tinted) palette.blue.copy(.1f) else palette.canvas
        Box(
            Modifier.fillMaxWidth().height(34.dp).background(back, ButtonShape)
                .border(1.dp, if (enabled && tinted) palette.blue.copy(.35f) else palette.line, ButtonShape),
            contentAlignment = Alignment.Center,
        ) { Label(text, 12, if (enabled) color else palette.muted.copy(.6f), bold = enabled) }
    }
}

@Composable
private fun End(side: Side) {
    Dot(side.accent, 5.dp)
    val ink = when {
        side == Side.Remote -> palette.violet
        palette.dark -> Cyan
        else -> Color(0xFF0E7490)
    }
    Label(if (side == Side.Local) "本机" else "远端", 12, ink)
}

@Composable
private fun OpenRow(files: FilesController, task: TransferTask) {
    // 同名文件等用户决定时速度是 0，不算卡住
    val asking = files.queue.conflict != null && task.phase == TaskPhase.Running && task.speed == 0L
    val (bar, ink) = when (task.phase) {
        TaskPhase.Paused -> palette.amber to palette.warnText
        TaskPhase.Interrupted, TaskPhase.Failed -> palette.rose to palette.rose
        TaskPhase.Waiting -> palette.muted to palette.muted
        else -> palette.blue to palette.blue
    }
    Column(Modifier.fillMaxWidth().padding(16.dp, 6.dp, 8.dp, 10.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            KindIcon(if (task.dir) FileKind.Folder else fileKind(task.name), 18.dp)
            Label(task.name, 13, modifier = Modifier.weight(1f))
            End(if (task.upload) Side.Local else Side.Remote)
            Symbol(Glyph.Next, palette.muted, 10.dp)
            End(if (task.upload) Side.Remote else Side.Local)
            if (task.phase.resumable) {
                val broken = task.phase != TaskPhase.Paused
                Action("继续", color = if (broken) Color.White else palette.blue, background = if (broken) palette.blue else palette.blue.copy(.1f), compact = true) {
                    files.resume(task.id)
                }
            } else Tool(Glyph.Pause, "暂停 ${task.name}", compact = true) { files.pause(task.id) }
            Tool(Glyph.Close, "取消 ${task.name}", compact = true) { files.cancel(task.id) }
        }
        val track = palette.track
        Canvas(Modifier.fillMaxWidth().padding(top = 4.dp, end = 8.dp).height(4.dp)) {
            drawRect(track)
            drawRect(bar, size = Size(size.width * task.fraction.coerceIn(0f, 1f), size.height))
        }
        Row(Modifier.fillMaxWidth().padding(top = 5.dp, end = 8.dp), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
            val count = if (task.dir && task.filesTotal > 0) " · ${task.filesDone}/${task.filesTotal} 个文件" else ""
            Label(
                if (task.total > 0) "${task.done.sizeText()} / ${task.total.sizeText()} · ${(task.fraction * 100).toInt()}%$count" else "",
                12, palette.muted,
            )
            Box(Modifier.weight(1f), contentAlignment = Alignment.CenterEnd) {
                Label(if (asking) "等待确认同名文件" else task.status, 12, ink, lines = 3)
            }
        }
    }
}

@Composable
private fun FinishedRow(files: FilesController, task: TransferTask) {
    val done = task.phase == TaskPhase.Done
    Row(
        Modifier.fillMaxWidth().heightIn(min = 52.dp).padding(start = 16.dp, end = 8.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        KindIcon(if (task.dir) FileKind.Folder else fileKind(task.name), 18.dp, faded = !done)
        Label(task.name, 13, if (done) palette.ink else palette.muted, modifier = Modifier.weight(1f))
        if (done) Symbol(Glyph.Check, palette.successText, 13.dp)
        Label(task.status, 12, if (done) palette.successText else palette.muted)
        if (done && task.locatable) Tool(Glyph.Folder, "定位 ${task.name}", compact = true) { files.locate(task) }
        Tool(Glyph.Trash, "移除记录 ${task.name}", compact = true) { files.remove(task.id) }
    }
}
