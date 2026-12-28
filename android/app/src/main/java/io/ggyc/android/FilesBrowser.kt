package io.ggyc.android

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.detectHorizontalDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.hoverable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsHoveredAsState
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.VerticalDivider
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.key.*
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlin.math.roundToInt
import java.io.File

private val StarColor = Color(0xFFF59E0B)

/** 手机上的一栏。 */
@Composable
internal fun FileBrowser(files: FilesController, side: Side, pickers: Pickers) {
    val pane = files.pane(side)
    Column(Modifier.fillMaxSize()) {
        Column(Modifier.padding(horizontal = 12.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Spacer(Modifier.height(8.dp))
            AddressBar(files, side)
            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                Navigation(files, side)
                Edits(files, side)
                Spacer(Modifier.weight(1f))
                Tool(Glyph.Search, "筛选", compact = true, enabled = pane.path != null) {
                    pane.filter = if (pane.filter == null) "" else null
                }
                Action(pane.sort.label, compact = true, color = palette.sub) { pane.sort = pane.sort.next() }
            }
            if (side == Side.Local) Row(Modifier.padding(bottom = 6.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Action("相册选图/视频", Modifier.weight(1f), Glyph.Image, color = palette.blue, background = palette.blue.copy(.07f), compact = true, onClick = pickers.media)
                Action("系统文件选择", Modifier.weight(1f), Glyph.Page, color = palette.blue, background = palette.blue.copy(.07f), compact = true, onClick = pickers.documents)
            }
            PaneInputs(files, pane)
        }
        HorizontalDivider(color = palette.line)
        Contents(files, side, pickers, Modifier.weight(1f)) { item -> FileRow(files, pane, item) }
    }
}

/** 平板上并排的一栏。 */
@Composable
internal fun FilePanel(files: FilesController, side: Side, title: String, pickers: Pickers, modifier: Modifier) {
    val pane = files.pane(side)
    Column(modifier.fillMaxHeight().background(palette.block, CardShape).padding(10.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Box(Modifier.size(3.dp, 14.dp).background(side.accent))
            Label(title, 14, bold = true, modifier = Modifier.weight(1f).padding(start = 8.dp))
            if (side == Side.Local) {
                Tool(Glyph.Image, "相册选图/视频", compact = true, onClick = pickers.media)
                Tool(Glyph.Page, "系统文件选择", compact = true, onClick = pickers.documents)
            }
            Edits(files, side)
            Tool(Glyph.Search, "筛选", compact = true, enabled = pane.path != null) {
                pane.filter = if (pane.filter == null) "" else null
            }
        }
        Row(verticalAlignment = Alignment.CenterVertically) {
            Navigation(files, side)
            AddressBar(files, side, Modifier.weight(1f))
        }
        PaneInputs(files, pane)
        Column(Modifier.weight(1f).clip(ButtonShape).background(palette.canvas).border(1.dp, palette.line, ButtonShape)) {
            TableHeader(files, pane)
            HorizontalDivider(color = palette.line)
            Contents(files, side, pickers, Modifier.weight(1f), count = false) { item -> TableRow(files, pane, item) }
        }
        val work = files.work?.takeIf { it.side == side }
        if (pane.chosen.isNotEmpty()) SelectionDock(files, side)
        else if (work != null) WorkBar(files, work)
        else Label(pane.count(), 12, palette.muted, modifier = Modifier.padding(4.dp, 2.dp))
    }
}

/** 手机横放时的一栏。只留一行工具，选中文件或输入时换成对应的一行，列表尽量高。 */
@Composable
internal fun ShortPanel(files: FilesController, side: Side, pickers: Pickers, modifier: Modifier) {
    val pane = files.pane(side)
    Column(modifier.fillMaxHeight(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        val typing = pane.naming || pane.filter != null
        if (typing) PaneInputs(files, pane)
        if (pane.chosen.isNotEmpty()) SelectionDock(files, side, short = true)
        else if (!typing) Row(verticalAlignment = Alignment.CenterVertically) {
            Box(Modifier.padding(end = 4.dp).size(3.dp, 18.dp).background(side.accent))
            Tool(Glyph.ArrowUp, "上级文件夹", background = Color.Transparent, compact = true, enabled = pane.path?.let { files.paths(side).parent(it) } != null) { files.up(side) }
            AddressBar(files, side, Modifier.weight(1f))
            Tool(Glyph.Search, "筛选", background = Color.Transparent, compact = true, enabled = pane.path != null) { pane.filter = "" }
            MoreMenu(files, pane, pickers)
        }
        Column(Modifier.weight(1f).clip(ButtonShape).background(palette.canvas).border(1.dp, palette.line, ButtonShape)) {
            Contents(files, side, pickers, Modifier.weight(1f)) { item -> FileRow(files, pane, item, dense = true) }
        }
        files.work?.takeIf { it.side == side }?.let { WorkBar(files, it) }
    }
}

@Composable
private fun MoreMenu(files: FilesController, pane: Pane, pickers: Pickers) {
    var open by remember { mutableStateOf(false) }
    val side = pane.side
    Box {
        Tool(Glyph.More, if (side == Side.Local) "本机的更多操作" else "远端的更多操作", background = Color.Transparent, compact = true) { open = true }
        DropdownMenu(open, { open = false }, containerColor = palette.canvas) {
            val row: @Composable (Glyph, String, Boolean, () -> Unit) -> Unit = { icon, label, enabled, act ->
                MenuRow(icon, label, enabled) { open = false; act() }
            }
            if (side == Side.Local) {
                row(Glyph.Image, "相册选图/视频", true, pickers.media)
                row(Glyph.Page, "系统文件选择", true, pickers.documents)
                HorizontalDivider(Modifier.padding(vertical = 4.dp), color = palette.line)
            }
            row(Glyph.ArrowLeft, "返回上一个文件夹", pane.history.isNotEmpty()) { files.back(side) }
            row(Glyph.FolderPlus, "新建文件夹", pane.path != null && pane.folder.folders) { pane.naming = true }
            row(Glyph.Refresh, "刷新", true) { files.refresh(side) }
            val items = pane.shown.filter { it.path == null }
            row(Glyph.Check, "全选", items.isNotEmpty()) { pane.selected = items.map { it.name }.toSet() }
            HorizontalDivider(Modifier.padding(vertical = 4.dp), color = palette.line)
            SortKey.entries.forEach { key ->
                val active = pane.sort.key == key
                MenuRow(
                    if (active) Glyph.Check else null,
                    "按${key.title}排序" + if (!active) "" else if (pane.sort.ascending) " ↑" else " ↓",
                    color = if (active) palette.blue else palette.ink,
                ) { open = false; pane.sort = pane.sort.pick(key) }
            }
        }
    }
}

@Composable
private fun MenuRow(icon: Glyph?, label: String, enabled: Boolean = true, color: Color = palette.ink, act: () -> Unit) {
    Row(
        Modifier.width(198.dp).heightIn(min = 44.dp).clickable(enabled = enabled, role = Role.Button, onClick = act).padding(horizontal = 14.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        val ink = if (enabled) color else palette.muted.copy(.5f)
        if (icon != null) Symbol(icon, ink, 16.dp) else Spacer(Modifier.width(16.dp))
        Label(label, 14, ink)
    }
}

private fun Pane.count() =
    if (filter.isNullOrBlank()) "共 ${folder.items.size} 项" else "筛选到 ${shown.size} / ${folder.items.size} 项"

@Composable
private fun Navigation(files: FilesController, side: Side) {
    val pane = files.pane(side)
    Tool(Glyph.ArrowLeft, "返回上一个文件夹", compact = true, enabled = pane.history.isNotEmpty()) { files.back(side) }
    Tool(Glyph.ArrowUp, "上级文件夹", compact = true, enabled = pane.path?.let { files.paths(side).parent(it) } != null) { files.up(side) }
}

@Composable
private fun Edits(files: FilesController, side: Side) {
    val pane = files.pane(side)
    Tool(Glyph.FolderPlus, "新建文件夹", compact = true, enabled = pane.path != null && pane.folder.folders) { pane.naming = !pane.naming }
    Tool(Glyph.Refresh, "刷新", compact = true) { files.refresh(side) }
}

@Composable
private fun PaneInputs(files: FilesController, pane: Pane) {
    if (pane.naming) InputRow(Glyph.FolderPlus, "新文件夹的名称", "", confirm = "新建", close = { pane.naming = false }) { files.mkdir(pane.side, it) }
    pane.filter?.let { filter ->
        InputRow(Glyph.Search, "在这个文件夹里筛选", filter, change = { pane.filter = it }, close = { pane.filter = null }) { }
    }
}

@Composable
private fun InputRow(
    icon: Glyph, hint: String, initial: String, confirm: String? = null, change: (String) -> Unit = {},
    close: () -> Unit, done: (String) -> Unit,
) {
    var text by remember { mutableStateOf(initial) }
    Row(
        Modifier.fillMaxWidth().padding(bottom = 6.dp).border(1.dp, palette.blue.copy(.5f), ButtonShape).padding(start = 12.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Symbol(icon, palette.muted, 16.dp)
        Field(TextFieldValue(text, TextRange(text.length)), hint, Modifier.weight(1f), { text = it.text; change(it.text) }, close) { done(text) }
        if (confirm != null) Action(confirm, color = palette.blue, background = Color.Transparent, compact = true) { done(text) }
        Tool(Glyph.Close, "关闭输入", background = Color.Transparent, compact = true, onClick = close)
    }
}

/** 一出现就取得焦点的单行输入。 */
@Composable
internal fun Field(
    value: TextFieldValue, hint: String, modifier: Modifier, change: (TextFieldValue) -> Unit, cancel: () -> Unit, done: () -> Unit,
) {
    // 光标和输入法组合状态由输入框自己保留，外面只关心文字
    var state by remember { mutableStateOf(value) }
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) { focus.requestFocus() }
    BasicTextField(
        state, { state = it; change(it) },
        modifier.focusRequester(focus).onPreviewKeyEvent {
            if (it.key == Key.Escape && it.type == KeyEventType.KeyDown) { cancel(); true } else false
        }.semantics { contentDescription = hint },
        singleLine = true, textStyle = TextStyle(color = palette.ink, fontSize = 14.sp), cursorBrush = SolidColor(palette.blue),
        keyboardOptions = KeyboardOptions(imeAction = ImeAction.Done), keyboardActions = KeyboardActions(onDone = { done() }),
        decorationBox = { field ->
            Box(contentAlignment = Alignment.CenterStart) {
                if (state.text.isEmpty()) Label(hint, 14, palette.muted)
                field()
            }
        },
    )
}

@Composable
private fun AddressBar(files: FilesController, side: Side, modifier: Modifier = Modifier) {
    val pane = files.pane(side)
    val path = pane.path
    val style = files.paths(side)
    var menu by remember(side) { mutableStateOf(false) }
    var editing by remember(side, path) { mutableStateOf(false) }
    Row(
        modifier.fillMaxWidth().height(42.dp).clip(ButtonShape).background(palette.canvas).border(1.dp, palette.line, ButtonShape),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box {
            Row(
                Modifier.fillMaxHeight().clickable(onClickLabel = "收藏和常用位置", role = Role.Button) { menu = true }.padding(horizontal = 11.dp),
                verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(5.dp),
            ) {
                Symbol(Glyph.Folder, StarColor, 18.dp, "收藏和常用位置")
                Symbol(Glyph.Down, palette.muted, 12.dp)
            }
            PlacesMenu(files, side, menu) { menu = false }
        }
        VerticalDivider(color = palette.line)
        if (editing && path != null) {
            var text by remember { mutableStateOf(path) }
            Field(TextFieldValue(path, TextRange(0, path.length)), "输入路径", Modifier.weight(1f).padding(horizontal = 10.dp),
                { text = it.text }, { editing = false }) {
                editing = false
                files.go(side, style.normalize(text))
            }
        } else {
            val scroll = rememberScrollState()
            LaunchedEffect(path, scroll.maxValue) { scroll.scrollTo(scroll.maxValue) }
            Row(
                Modifier.weight(1f).fillMaxHeight().clickable(enabled = path != null, onClickLabel = "输入路径") { editing = true }
                    .horizontalScroll(scroll).padding(horizontal = 6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                val crumbs = path?.let(style::crumbs).orEmpty()
                crumbs.forEachIndexed { i, crumb ->
                    val last = i == crumbs.lastIndex
                    if (i > 0) Symbol(Glyph.Next, palette.muted, 10.dp)
                    Box(
                        Modifier.fillMaxHeight().clickable(enabled = !last) { files.go(side, crumb.path) }.padding(horizontal = 6.dp),
                        contentAlignment = Alignment.Center,
                    ) { Label(crumb.label, 13, if (last) palette.ink else palette.sub, last) }
                }
            }
        }
        if (!path.isNullOrEmpty()) {
            val starred = files.isFavorite(side, path)
            Box(
                Modifier.size(42.dp).clickable(role = Role.Button) { files.toggleFavorite(side, path) },
                contentAlignment = Alignment.Center,
            ) { FavoriteStar(starred, if (starred) "取消收藏" else "收藏这个文件夹") }
        }
    }
}

@Composable
private fun FavoriteStar(filled: Boolean, label: String?) {
    Box(contentAlignment = Alignment.Center) {
        if (filled) androidx.compose.material3.Icon(Glyph.Star.filled, null, Modifier.size(18.dp), tint = StarColor)
        Symbol(Glyph.Star, if (filled) StarColor else palette.muted, 18.dp, label)
    }
}

@Composable
private fun PlacesMenu(files: FilesController, side: Side, open: Boolean, close: () -> Unit) {
    val current = files.pane(side).path
    val style = files.paths(side)
    DropdownMenu(open, close, containerColor = palette.canvas) {
        val row: @Composable (String, String, Boolean) -> Unit = { label, path, favorite ->
            val active = current != null && style.same(current, path)
            Row(
                Modifier.widthIn(min = 260.dp, max = 340.dp).fillMaxWidth().heightIn(min = 44.dp)
                    .background(if (active) palette.blue.copy(.07f) else Color.Transparent)
                    .clickable { close(); files.go(side, path) }.padding(start = 14.dp, end = if (favorite) 2.dp else 14.dp),
                verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (favorite) FavoriteStar(true, null)
                Label(label, 13, if (active) palette.blue else palette.ink, modifier = Modifier.widthIn(max = 130.dp))
                Label(path, 12, palette.muted, modifier = Modifier.weight(1f))
                if (favorite) Tool(Glyph.Close, "取消收藏 $label", background = Color.Transparent, compact = true) { files.toggleFavorite(side, path) }
            }
        }
        val favorites = files.favorites(side)
        if (favorites.isNotEmpty()) {
            MenuTitle("收藏的文件夹")
            favorites.forEach { row(style.leaf(it), it, true) }
            HorizontalDivider(Modifier.padding(vertical = 6.dp), color = palette.line)
        }
        MenuTitle("常用位置")
        // Mac 没有盘符
        if (side == Side.Remote && files.remotePlaces.any { WindowsPaths.isDrive(it.path) }) row(WindowsPaths.COMPUTER, "", false)
        files.places(side).forEach { row(it.label, it.path, false) }
    }
}

@Composable
private fun MenuTitle(text: String) = Label(text, 12, palette.muted, modifier = Modifier.padding(14.dp, 4.dp))

/** 列表，以及打不开、空文件夹、断线时的说明。 */
@Composable
private fun Contents(
    files: FilesController, side: Side, pickers: Pickers, modifier: Modifier, count: Boolean = true,
    row: @Composable (FileItem) -> Unit,
) {
    val pane = files.pane(side)
    val link = files.link
    LaunchedEffect(pane.highlight, pane.list) {
        val at = pane.shown.indexOfFirst { it.name == pane.highlight }
        if (at >= 0) pane.list.requestScrollToItem(at)
    }
    var pressed by remember { mutableStateOf(Offset.Zero) }
    val haptics = LocalHapticFeedback.current
    Box(modifier.fillMaxWidth().pointerInput(Unit) {
        // 只记下按在哪里，菜单在手指旁边弹出
        awaitEachGesture { pressed = awaitFirstDown(requireUnconsumed = false, pass = PointerEventPass.Initial).position }
    }.pointerInput(pane) {
        detectTapGestures(onLongPress = {
            if (pane.path != null) {
                haptics.performHapticFeedback(HapticFeedbackType.LongPress)
                pane.menu = FileMenu(null)
            }
        })
    }) {
        ContextMenu(files, pane, pickers, pressed)
        if (pane.path == null) {
            val lost = (link as? FileLink.Lost)?.takeIf { side == Side.Remote }
            when {
                lost != null -> EmptyHint(Glyph.Alert, "连接中断", lost.reason) {
                    Action("重新连接", icon = Glyph.Refresh, primary = true) { files.reconnect() }
                }
                pane.error.isNotEmpty() -> EmptyHint(Glyph.Alert, "打不开这个文件夹", pane.error) {
                    if (side == Side.Local && !files.canBrowse) Action("允许访问存储", primary = true, onClick = pickers.access)
                    else Action("重试", icon = Glyph.Refresh) { files.refresh(side) }
                }
                else -> Column(
                    Modifier.fillMaxWidth().padding(top = 60.dp),
                    horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(14.dp),
                ) {
                    CircularProgressIndicator(Modifier.size(28.dp), strokeWidth = 2.5.dp)
                    Label((link as? FileLink.Connecting)?.takeIf { side == Side.Remote }?.text ?: "正在读取…", 13, palette.sub, lines = 3)
                }
            }
            return@Box
        }
        LazyColumn(Modifier.fillMaxSize(), state = pane.list) {
            if (side == Side.Remote && link is FileLink.Lost) item { LostHint(link) { files.reconnect() } }
            if (side == Side.Local && !files.canBrowse) item { AccessHint(files, pickers) }
            items(pane.shown, key = { "/" + it.name }) { item ->
                row(item)
                HorizontalDivider(color = palette.line)
            }
            item {
                val text = when {
                    pane.folder.items.isEmpty() -> "此文件夹为空"
                    pane.shown.isEmpty() -> "没有匹配的文件"
                    count -> pane.count()
                    else -> null
                }
                if (text != null) Box(Modifier.fillMaxWidth().padding(18.dp), contentAlignment = Alignment.Center) { Label(text, 12, palette.muted) }
            }
        }
        if (pane.loading) SlowIndicator(pane, Modifier.align(Alignment.TopCenter))
    }
}

/** 长按弹出的菜单。内容和电脑端的右键菜单一致，手机上的文件另外可以打开和分享。 */
@Composable
private fun ContextMenu(files: FilesController, pane: Pane, pickers: Pickers, at: Offset) {
    val menu = pane.menu
    // 收起的动画里仍显示原来的内容
    var last by remember { mutableStateOf(menu) }
    if (menu != null) last = menu
    val item = last?.item
    val side = pane.side
    val targets = item?.takeIf { it.path == null }?.let(pane::targets).orEmpty()
    val into = item?.takeIf { it.dir && targets.size <= 1 }
    val count = files.clip?.items?.size ?: 0
    val close = { pane.menu = null }
    Box(Modifier.offset { IntOffset(at.x.roundToInt(), at.y.roundToInt()) }) {
        DropdownMenu(menu != null, close, containerColor = palette.canvas) {
            val row: @Composable (Glyph, String, Boolean, Color, () -> Unit) -> Unit = { icon, label, enabled, color, act ->
                MenuRow(icon, label, enabled, color) { close(); act() }
            }
            val dir = pane.path
            if (side == Side.Local && dir != null && targets.any { !it.dir }) {
                fun chosen() = targets.map { File(dir, it.name) }
                if (targets.size == 1) row(Glyph.Open, "用默认应用打开", true, palette.ink) { pickers.open(chosen().single()) }
                // 别的应用收不了文件夹
                val label = if (targets.size > 1) "分享 (${targets.size})" else "分享"
                row(Glyph.Export, label, targets.none { it.dir }, palette.ink) { pickers.share(chosen()) }
                HorizontalDivider(Modifier.padding(vertical = 4.dp), color = palette.line)
            }
            if (targets.isNotEmpty()) row(Glyph.Copy, "复制", true, palette.ink) { files.copy(side, targets) }
            // “此电脑”本身放不了东西，盘符里可以
            if (into != null || !pane.path.isNullOrEmpty()) {
                val label = if (into != null) "粘贴到此文件夹" else if (count > 1) "粘贴 ($count)" else "粘贴"
                row(Glyph.Paste, label, files.canPaste(side, into), palette.ink) { files.paste(side, into) }
            }
            if (targets.isNotEmpty()) {
                val editable = pane.folder.editable(targets)
                row(Glyph.Edit, "重命名", editable && targets.size == 1, palette.ink) { files.askRename(side, targets.single()) }
                HorizontalDivider(Modifier.padding(vertical = 4.dp), color = palette.line)
                row(Glyph.Trash, if (targets.size > 1) "删除 (${targets.size})" else "删除", editable, palette.rose) { files.askDelete(side, targets) }
            } else {
                if (!pane.path.isNullOrEmpty() && item == null) row(Glyph.FolderPlus, "新建文件夹", pane.folder.folders, palette.ink) { pane.naming = true }
                row(Glyph.Refresh, "刷新", true, palette.ink) { files.refresh(side) }
            }
        }
    }
}

/** 很快就能打开时不闪一下。 */
@Composable
private fun SlowIndicator(pane: Pane, modifier: Modifier) {
    var slow by remember(pane.job) { mutableStateOf(false) }
    LaunchedEffect(pane.job) { kotlinx.coroutines.delay(300); slow = true }
    if (slow) CircularProgressIndicator(modifier.padding(top = 14.dp).size(24.dp), strokeWidth = 2.5.dp)
}

@Composable
private fun LostHint(link: FileLink.Lost, retry: () -> Unit) {
    Block(Modifier.padding(12.dp, 10.dp), color = palette.rose.copy(.08f), padding = 12.dp, gap = 4.dp) {
        Label(link.reason.ifEmpty { "连接中断" }, 13, palette.rose, lines = 4)
        Action(if (link.retrying) "立即重连" else "重新连接", icon = Glyph.Refresh, compact = true, onClick = retry)
    }
}

@Composable
private fun AccessHint(files: FilesController, pickers: Pickers) {
    Block(Modifier.padding(12.dp, 10.dp), padding = 12.dp, gap = 8.dp) {
        Label(
            if (Storage.settingsPage) "这里只列出 GG远程 保存的文件。发送照片和文档可以直接从相册或系统文件里选，想浏览整个${Storage.deviceLabel(androidx.compose.ui.platform.LocalContext.current)}需要授权。"
            else "接收文件和浏览存储需要授权。发送照片和文档可以直接从相册或系统文件里选。",
            12, palette.sub, lines = 5,
        )
        Action("允许访问全部文件", color = palette.blue, background = palette.blue.copy(.08f), compact = true, onClick = pickers.access)
    }
}

@Composable
internal fun KindIcon(kind: FileKind, size: Dp = 20.dp, faded: Boolean = false) {
    val (icon, color) = when (kind) {
        FileKind.Folder -> Glyph.Folder to StarColor
        FileKind.Image -> Glyph.Image to Color(0xFF0EA5E9)
        FileKind.Video -> Glyph.Film to palette.violet
        FileKind.Audio -> Glyph.Music to Color(0xFFEC4899)
        FileKind.Pdf -> Glyph.PageText to palette.rose
        FileKind.Text -> Glyph.PageText to palette.green
        FileKind.Archive -> Glyph.Archive to Color(0xFFD97706)
        FileKind.App -> Glyph.Program to palette.blue
        FileKind.Other -> Glyph.Page to palette.muted
    }
    Symbol(icon, if (faded) color.copy(.5f) else color, size)
}

@Composable
private fun Pane.rowColor(item: FileItem) = when {
    menu?.item?.name == item.name -> palette.blue.copy(.12f)
    item.name in selected -> palette.blue.copy(.07f)
    item.name == highlight -> palette.amber.copy(.14f)
    else -> Color.Transparent
}

/** 点文件夹进入，点文件勾选，长按弹出菜单。 */
private fun Modifier.rowClicks(files: FilesController, pane: Pane, item: FileItem) = combinedClickable(
    onLongClickLabel = "更多操作", onLongClick = { pane.menu = FileMenu(item) },
) { if (item.dir) files.enter(pane.side, item) else pane.toggle(item) }

@Composable
private fun FileRow(files: FilesController, pane: Pane, item: FileItem, dense: Boolean = false) {
    Row(
        Modifier.fillMaxWidth().heightIn(min = if (dense) 48.dp else 60.dp).background(pane.rowColor(item))
            .rowClicks(files, pane, item)
            .padding(start = 4.dp, end = if (dense) 6.dp else 12.dp, top = if (dense) 2.dp else 5.dp, bottom = if (dense) 2.dp else 5.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (item.path != null) Spacer(Modifier.width(40.dp))
        else Check(item.name in pane.selected, "选择 ${item.name}") { pane.toggle(item) }
        Box(Modifier.size(if (dense) 30.dp else 36.dp).background(palette.block, ButtonShape), contentAlignment = Alignment.Center) {
            KindIcon(item.kind(), faded = item.dim)
        }
        Column(Modifier.weight(1f).padding(horizontal = 11.dp)) {
            Label(item.name, 14, if (item.dim) palette.muted else palette.ink, item.dir)
            Label(listOfNotNull(
                item.mtime.takeIf { it > 0 }?.fileTime(),
                when { item.path != null -> "磁盘"; item.dir && item.locked -> "文件夹 · 只读"; item.dir -> "文件夹"; else -> item.size.sizeText() },
            ).joinToString(" · "), 12, palette.muted)
        }
        if (item.dir) Symbol(Glyph.Next, palette.muted, 15.dp)
        else Action(
            if (pane.side == Side.Local) "↑ 发送" else "↓ 下载", color = palette.blue, background = palette.blue.copy(.08f), compact = true,
            onLongClick = { pane.menu = FileMenu(item) },
        ) { files.transfer(pane.side, listOf(item)) }
    }
}

@Composable
private fun TableHeader(files: FilesController, pane: Pane) {
    val (date, size) = files.columns(pane.side)
    val items = pane.shown.filter { it.path == null }
    val all = items.isNotEmpty() && items.all { it.name in pane.selected }
    Row(Modifier.fillMaxWidth().height(40.dp).background(palette.block.copy(.6f)), verticalAlignment = Alignment.CenterVertically) {
        Check(all, "全选") { on -> pane.selected = if (on) items.map { it.name }.toSet() else emptySet() }
        SortTitle(pane, SortKey.Name, "名称", Modifier.weight(1f))
        ColumnHandle(files, pane.side, "调整名称列宽") { moved, d, s -> d - moved to s }
        SortTitle(pane, SortKey.Modified, "修改日期", Modifier.width(date.dp - 12.dp))
        ColumnHandle(files, pane.side, "调整日期列宽") { moved, d, s -> d + moved to s - moved }
        SortTitle(pane, SortKey.Size, "大小", Modifier.width(size.dp - 12.dp), Arrangement.End)
        Spacer(Modifier.width(12.dp))
    }
}

@Composable
private fun SortTitle(pane: Pane, key: SortKey, title: String, modifier: Modifier, align: Arrangement.Horizontal = Arrangement.Start) {
    val active = pane.sort.key == key
    Row(
        modifier.fillMaxHeight().clickable(onClickLabel = "按${title}排序") { pane.sort = pane.sort.pick(key) },
        horizontalArrangement = align, verticalAlignment = Alignment.CenterVertically,
    ) {
        Label(title + if (!active) "" else if (pane.sort.ascending) " ↑" else " ↓", 12, if (active) palette.ink else palette.muted)
    }
}

@Composable
private fun ColumnHandle(files: FilesController, side: Side, label: String, move: (Float, Float, Float) -> Pair<Float, Float>) {
    val density = androidx.compose.ui.platform.LocalDensity.current
    Box(
        Modifier.width(12.dp).fillMaxHeight().semantics { contentDescription = label }.pointerInput(side) {
            detectHorizontalDragGestures(onDragEnd = { files.saveColumns(side) }) { change, delta ->
                change.consume()
                val (date, size) = files.columns(side)
                val (d, s) = move(with(density) { delta.toDp().value }, date, size)
                files.resize(side, d, s)
            }
        },
        contentAlignment = Alignment.CenterStart,
    ) { VerticalDivider(Modifier.height(16.dp), color = palette.muted.copy(.35f)) }
}

@Composable
private fun TableRow(files: FilesController, pane: Pane, item: FileItem) {
    val (date, size) = files.columns(pane.side)
    val hover = remember { MutableInteractionSource() }
    val hovered by hover.collectIsHoveredAsState()
    Row(
        Modifier.fillMaxWidth().heightIn(min = 46.dp).background(pane.rowColor(item)).hoverable(hover)
            .rowClicks(files, pane, item),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (item.path != null) Spacer(Modifier.width(40.dp))
        else Check(item.name in pane.selected, "选择 ${item.name}") { pane.toggle(item) }
        KindIcon(item.kind(), 18.dp, item.dim)
        Label(item.name, 13, if (item.dim) palette.muted else palette.ink, modifier = Modifier.weight(1f).padding(horizontal = 8.dp))
        if (hovered && item.path == null) {
            Action(if (pane.side == Side.Local) "发送 →" else "← 下载", color = palette.blue, background = palette.blue.copy(.08f), compact = true) {
                files.transfer(pane.side, listOf(item))
            }
        } else {
            Label(if (item.mtime > 0) item.mtime.fileTime() else "", 12, palette.sub, modifier = Modifier.width(date.dp))
            Row(Modifier.width(size.dp), horizontalArrangement = Arrangement.End) {
                Label(if (item.dir) "—" else item.size.sizeText(), 12, palette.sub)
            }
        }
        Spacer(Modifier.width(12.dp))
    }
}
