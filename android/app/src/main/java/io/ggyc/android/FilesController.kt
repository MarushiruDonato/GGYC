package io.ggyc.android

import android.content.Intent
import android.net.Uri
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.runtime.*
import kotlinx.coroutines.*
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

/** 一侧正在浏览的目录。 */
internal class Pane(val side: Side, sort: Sort = Sort()) {
    /** 还没有打开过任何目录时为空。 */
    var path by mutableStateOf<String?>(null)
    var folder by mutableStateOf(Folder(emptyList()))
    var loading by mutableStateOf(false)
    var error by mutableStateOf("")
    var filter by mutableStateOf<String?>(null)
    var naming by mutableStateOf(false)
    var sort by mutableStateOf(sort)
    var selected by mutableStateOf(emptySet<String>())
    /** 从传输队列定位过来的文件。 */
    var highlight by mutableStateOf<String?>(null)
    /** 长按弹出的菜单。 */
    var menu by mutableStateOf<FileMenu?>(null)
    val history = mutableStateListOf<String>()
    var list by mutableStateOf(LazyListState())
    var job: Job? = null
        private set
    /** 正在列目录时又要刷新，列完再来一次。 */
    private var stale = false

    val shown by derivedStateOf { folder.items.arranged(filter.orEmpty(), this.sort) }
    val chosen by derivedStateOf { folder.items.filter { it.name in selected } }

    fun toggle(item: FileItem) {
        selected = if (item.name in selected) selected - item.name else selected + item.name
    }

    /** 菜单作用在哪些项上：长按的那一项在勾选里时是全部勾选的，否则只是它自己。 */
    fun targets(item: FileItem) = if (item.name in selected) chosen else listOf(item)

    /** 列目录，[work] 结束时把 [loading] 改回去。上一次没列完的话直接取消。 */
    fun load(scope: CoroutineScope, refresh: () -> Unit, work: suspend () -> Unit) {
        job?.cancel()
        loading = true
        stale = false
        job = scope.launch {
            work()
            if (stale) refresh()
        }
    }

    /** 刷新前调用，返回现在能不能列。正在列的不打断，否则连续传完很多文件时一直列不完，用户点开的文件夹也进不去。 */
    fun canRefresh(): Boolean {
        stale = loading
        return !loading
    }

    fun reset() {
        job?.cancel()
        menu = null
        path = null
        folder = Folder(emptyList())
        loading = false
        error = ""
        filter = null
        naming = false
        selected = emptySet()
        highlight = null
        history.clear()
    }
}

/** [item] 是长按的那一行，空白处为空。 */
internal class FileMenu(val item: FileItem?)

/** 正在进行的复制、改名或删除，一次只做一件。只有复制能中途停下。 */
internal class Work(val side: Side, val label: String, val stoppable: Boolean)

/** 应用持有一个文件传输会话。页面可以重建，切到后台时由 [FilesService] 保活。 */
internal class FilesController(private val app: GgycApp) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    /** 打开和关闭依次进行：重新打开时要等上一次的进度存完。 */
    private val turn = Mutex()
    private var running: Job? = null
    private var messageTimer: Job? = null

    var device by mutableStateOf<Device?>(null)
        private set
    var link by mutableStateOf<FileLink>(FileLink.Connecting("正在联系对方…"))
        private set
    var queue by mutableStateOf(TransferQueue())
        private set
    var message by mutableStateOf("")
        private set
    var clip by mutableStateOf<Clip?>(null)
        private set
    var ask by mutableStateOf<Ask?>(null)
        private set
    var work by mutableStateOf<Work?>(null)
        private set
    private var working: Job? = null
    /** 还有事情没做完，切到后台要保活，离开页面要提醒。 */
    val busy get() = queue.busy || work != null
    var side by mutableStateOf(Side.Remote)
    var expanded by mutableStateOf(false)
    var visible by mutableStateOf(false)
        private set
    /** 正在用的页面，包括停在后台的。 */
    private var page: Any? = null
    val attached get() = page != null
    val remote = Pane(Side.Remote)
    val local = Pane(Side.Local)
    /** 刚交给别的应用打开的文件，回来时可能已经改过。 */
    var opened: File? = null
    var remotePlaces by mutableStateOf(emptyList<Place>())
        private set
    var localPlaces by mutableStateOf(emptyList<Place>())
        private set
    var canBrowse by mutableStateOf(false)
        private set
    private var localPaths = LocalPaths(emptyList())
    private val widths = mutableStateMapOf<Side, List<Float>>()
    private var favorites by mutableStateOf<Map<Side, List<String>>>(emptyMap())

    fun pane(side: Side) = if (side == Side.Remote) remote else local
    fun other(side: Side) = pane(if (side == Side.Remote) Side.Local else Side.Remote)
    fun paths(side: Side): PathStyle = if (side == Side.Remote) RemotePaths else localPaths
    fun places(side: Side) = if (side == Side.Remote) remotePlaces else localPlaces
    fun favorites(side: Side) = favorites[side].orEmpty()

    /** 平板上日期和大小两列的宽度，单位 dp。 */
    fun columns(side: Side) = widths[side] ?: app.prefs.columns(side) ?: listOf(96f, 76f)

    fun resize(side: Side, date: Float, size: Float) {
        widths[side] = listOf(date.coerceIn(64f, 200f), size.coerceIn(56f, 160f))
    }

    fun saveColumns(side: Side) = app.prefs.saveColumns(side, columns(side))

    fun open(target: Device) {
        val again = device?.id == target.id
        if (again && running?.isActive == true) return
        val previous = device?.takeIf { it.id != target.id }
        if (previous != null && queue.busy) say("和「${previous.name}」的传输已暂停，重新打开后可以继续")
        running?.cancel()
        device = target
        link = FileLink.Connecting("正在联系对方…")
        queue = TransferQueue()
        // 上次没打开、重建页面或点重连时是同一台电脑，浏览到哪里和复制了什么都留着
        if (!again) {
            dropWork()
            expanded = false
            side = Side.Remote
            remote.reset()
            local.reset()
            remotePlaces = emptyList()
            favorites = mapOf(Side.Remote to app.prefs.favorites(target.id), Side.Local to app.prefs.favorites(null))
        }
        storageChanged()
        app.record("打开文件传输")
        running = scope.launch {
            attempt({ link = FileLink.Lost(it, false) }) {
                turn.withLock {
                    Bridge.init(app)
                    if (previous != null) command(previous.id, "close")
                    command(target.id, "open", "name" to app.prefs.settings().name)
                }
                follow(target.id)
            }
        }
    }

    fun attach(owner: Any) {
        page = owner
    }

    /** 页面真正结束。新页面可能已经接手，这时什么也不做。没传完的由后台服务接着传。 */
    fun detach(owner: Any) {
        if (page !== owner) return
        page = null
        if (!busy) close()
    }

    /** 已取消配对。原生层会清掉任务和进度，这里不能再让它保存。 */
    fun forget(id: String) {
        if (device?.id == id) reset()
    }

    /** 没传完的暂停并存好，下次打开后点「继续」。 */
    fun close() {
        val id = device?.id ?: return
        reset()
        scope.launch {
            attempt({ app.record("关闭文件传输失败") }) { turn.withLock { command(id, "close") } }
        }
    }

    private fun reset() {
        running?.cancel()
        running = null
        dropWork()
        device = null
        queue = TransferQueue()
        remote.reset()
        local.reset()
    }

    private fun dropWork() {
        working?.cancel()
        work = null
        clip = null
        ask = null
    }

    private suspend fun command(id: String, action: String, vararg params: Pair<String, Any?>) =
        Bridge.request(obj("op" to "files", "device" to id, "command" to obj("do" to action, *params)))

    private fun send(action: String, vararg params: Pair<String, Any?>) {
        val id = device?.id ?: return
        scope.launch { attempt(::say) { command(id, action, *params) } }
    }

    private suspend fun follow(id: String) {
        var version = 0L
        while (true) {
            val state = command(id, "state", "version" to version)
            if (state.has("version")) {
                version = state.getLong("version")
                apply(state)
            }
            delay(if (visible) 250 else 1_000)
        }
    }

    private fun apply(state: JSONObject) {
        val before = queue.tasks.associate { it.id to it.phase }
        val was = link
        link = FileLink.parse(state.getJSONObject("link"))
        queue = TransferQueue.parse(state)
        state.optJSONObject("places")?.let { known ->
            remotePlaces = known.optJSONArray("places").objects().map { Place(it.getString("label"), it.getString("path")) }
            if (link == FileLink.Connected && was != link) {
                val path = remote.path
                if (path == null) go(Side.Remote, RemotePaths.normalize(known.text("home")), remember = false) else refresh(Side.Remote)
            }
        }
        state.optJSONArray("notices").strings().lastOrNull()?.let(::say)
        queue.tasks.filter { it.phase == TaskPhase.Done && !it.past && before[it.id] != TaskPhase.Done }.forEach(::arrived)
        keepAlive()
    }

    private fun keepAlive() {
        if (busy && visible && !FilesService.running) FilesService.start(app)
    }

    private fun arrived(task: TransferTask) {
        val local = task.local
        if (!task.upload && local != null) scope.launch(Dispatchers.IO) { Storage.announce(app, local) }
        if (local?.startsWith("content:") == true && queue.tasks.none { it.local == local && !it.phase.finished }) {
            scope.launch(Dispatchers.IO) { Storage.release(app, local) }
        }
        val side = if (task.upload) Side.Remote else Side.Local
        if (pane(side).path?.let { paths(side).same(it, task.dest) } == true) refresh(side)
    }

    fun show(on: Boolean) {
        visible = on
        if (!on || device == null) return
        // 权限可能是在系统设置里改的；后台被冻结期间连接可能已经断了
        storageChanged()
        if (link is FileLink.Lost) reconnect()
    }

    /** 回到页面，可能是从刚打开文件的应用回来的。 */
    fun returned() {
        val file = opened ?: return
        opened = null
        if (device == null) return
        refresh(Side.Local)
        scope.launch(Dispatchers.IO) { Storage.scan(app, listOf(file.path)) }
    }

    fun storageChanged() {
        val granted = Storage.canBrowse(app)
        val changed = granted != canBrowse
        canBrowse = granted
        localPaths = LocalPaths(Storage.roots(app))
        localPlaces = Storage.places(app)
        if (changed || local.path == null) go(Side.Local, local.path ?: Storage.downloads, remember = false)
    }

    /** 底部的深色提示，过几秒自己消失。 */
    fun say(text: String) {
        message = text
        messageTimer?.cancel()
        messageTimer = scope.launch {
            delay(3_200)
            message = ""
        }
    }

    // 浏览

    private suspend fun browse(side: Side, action: String, vararg params: Pair<String, Any?>): JSONObject {
        val target = if (side == Side.Remote) device?.id ?: error("文件传输已关闭") else null
        // 直接从通知进来时，本机目录可能比建立连接先读
        Bridge.init(app)
        return Bridge.run(obj("kind" to "files", "device" to target, "browse" to obj("do" to action, *params)))
    }

    /** 打开目录。打不开时留在原来的位置，只提示原因。 */
    fun go(side: Side, path: String, remember: Boolean = true, highlight: String? = null, arrived: () -> Unit = {}) {
        val pane = pane(side)
        val from = pane.path
        pane.load(scope, { refresh(side) }) {
            attempt({ reason ->
                pane.loading = false
                if (pane.path == null) pane.error = reason else say(reason)
            }) {
                val folder = if (side == Side.Remote && path.isEmpty()) computer() else Folder.parse(browse(side, "list", "path" to path))
                val moved = from != path
                if (moved && remember && from != null) pane.history += from
                pane.path = path
                pane.folder = folder
                pane.error = ""
                pane.loading = false
                pane.highlight = highlight
                if (moved) {
                    pane.menu = null
                    pane.selected = emptySet()
                    pane.filter = null
                    pane.naming = false
                    pane.list = LazyListState()
                } else {
                    pane.selected = pane.selected intersect folder.items.map { it.name }.toSet()
                }
                arrived()
            }
        }
    }

    private fun computer() = Folder(
        remotePlaces.filter { WindowsPaths.isDrive(it.path) }.map { FileItem(it.label, dir = true, path = it.path) },
        files = false, folders = false,
    )

    fun enter(side: Side, item: FileItem) {
        val pane = pane(side)
        go(side, item.path ?: paths(side).join(pane.path ?: return, item.name))
    }

    fun back(side: Side): Boolean {
        val pane = pane(side)
        val path = pane.history.lastOrNull() ?: return false
        go(side, path, remember = false) { pane.history.removeLastOrNull() }
        return true
    }

    fun up(side: Side) {
        pane(side).path?.let { paths(side).parent(it) }?.let { go(side, it) }
    }

    fun refresh(side: Side) {
        if (!pane(side).canRefresh()) return
        val path = pane(side).path
        when {
            path != null -> go(side, path, remember = false, highlight = pane(side).highlight)
            side == Side.Local -> storageChanged()
            else -> reconnect()
        }
    }

    fun mkdir(side: Side, name: String) {
        val pane = pane(side)
        val parent = pane.path ?: return
        nameProblem(name)?.let { return say(it) }
        scope.launch {
            attempt(::say) {
                browse(side, "mkdir", "parent" to parent, "name" to name.trim())
                pane.naming = false
                if (pane.path == parent) go(side, parent, remember = false, highlight = name.trim())
            }
        }
    }

    fun isFavorite(side: Side, path: String) = favorites(side).any { paths(side).same(it, path) }

    fun toggleFavorite(side: Side, path: String) {
        editFavorites(side) { list ->
            val kept = list.filterNot { paths(side).same(it, path) }
            if (kept.size == list.size) kept + path else kept
        }
    }

    // 传输

    /** 不能放进 [to] 这一侧时说明原因，可以时返回目标目录。 */
    private fun destination(to: Side, folders: Boolean, files: Boolean): String? {
        val pane = pane(to)
        val path = pane.path
        val problem = when {
            path.isNullOrEmpty() -> if (to == Side.Remote) "请先在「远端」打开要保存到的文件夹" else "请先在「本机」打开要保存到的文件夹"
            (folders && !pane.folder.folders) || (files && !pane.folder.files) -> "目标文件夹是只读的，不能保存到这里"
            else -> return path
        }
        say(problem)
        return null
    }

    fun transfer(from: Side, items: List<FileItem>) {
        val dir = pane(from).path ?: return
        if (items.isEmpty()) return
        val dest = destination(other(from).side, items.any { it.dir }, items.any { !it.dir }) ?: return
        pane(from).selected = emptySet()
        enqueue(from, dir, items, dest)
    }

    private fun enqueue(from: Side, dir: String, items: List<FileItem>, dest: String) {
        val list = items.map {
            obj("path" to (it.path ?: paths(from).join(dir, it.name)), "name" to it.name, "dir" to it.dir, "size" to it.size)
        }
        add(from == Side.Local, list, dest)
    }

    fun sendPicked(uris: List<Uri>) {
        if (uris.isEmpty()) return
        val dest = destination(Side.Remote, folders = false, files = true) ?: return
        scope.launch {
            val list = withContext(Dispatchers.IO) { uris.distinct().map { Storage.picked(app, it) } }
            add(upload = true, list, dest)
        }
    }

    private fun add(upload: Boolean, items: List<JSONObject>, dest: String) {
        send("add", "upload" to upload, "items" to JSONArray(items), "dest" to dest)
        expanded = true
    }

    // 管理文件：两侧都能用。同一侧粘贴是在那台设备上直接复制，跨侧粘贴走传输队列

    fun copy(side: Side, items: List<FileItem>) {
        val pane = pane(side)
        clip = Clip(side, pane.path ?: return, items.ifEmpty { return })
        pane.selected = emptySet()
        say("已复制" + (if (items.size == 1) "：${items[0].name}" else " ${items.size} 项") + "，可以长按粘贴到任意一侧")
    }

    /** 能不能粘贴到 [into] 里，为空时是当前文件夹。 */
    fun canPaste(side: Side, into: FileItem?): Boolean {
        val items = clip?.items ?: return false
        if (into != null) return !into.locked
        val folder = pane(side).folder
        return !pane(side).path.isNullOrEmpty() && items.all { if (it.dir) folder.folders else folder.files }
    }

    fun paste(side: Side, into: FileItem?) {
        val clip = clip ?: return
        if (!canPaste(side, into)) return say("需要管理员权限，不能粘贴到这里")
        val here = pane(side).path ?: return
        val dest = if (into == null) here else into.path ?: paths(side).join(here, into.name)
        if (clip.side != side) return enqueue(clip.side, clip.dir, clip.items, dest)
        val pane = pane(side)
        val before = pane.folder.items.map { it.name }.toSet()
        manage(side, "正在复制 ${clip.items.size} 项…", stoppable = true) {
            val known = if (side == Side.Local) withContext(Dispatchers.IO) { Storage.names(dest) } else emptySet()
            try {
                val result = Outcome.parse(browse(side, "copy", "dir" to clip.dir, "names" to names(clip.items), "to" to dest))
                say(result.report("粘贴", clip.items.first().name))
            } finally {
                if (side == Side.Local) scope.launch(Dispatchers.IO) {
                    (Storage.names(dest) - known).forEach { Storage.announce(app, paths(side).join(dest, it)) }
                }
            }
            // 刷新后滚到新出现的那一项
            if (pane.path == dest) go(side, dest, remember = false) {
                pane.highlight = pane.shown.firstOrNull { it.name !in before }?.name
            }
        }
    }

    fun stopWork() {
        val stopped = work?.takeIf { it.stoppable } ?: return
        working?.cancel()
        work = null
        say("已停止复制，复制好的留着")
        scope.launch {
            // 没复制完的那一项要等一会儿才清掉
            delay(600)
            if (device != null) refresh(stopped.side)
        }
    }

    fun askRename(side: Side, item: FileItem) = editing(side, listOf(item)) { Ask.Rename(side, it, item) }
    fun askDelete(side: Side, items: List<FileItem>) = editing(side, items) { Ask.Delete(side, it, items) }

    fun dismiss() {
        ask = null
    }

    private fun editing(side: Side, items: List<FileItem>, make: (String) -> Ask) {
        val pane = pane(side)
        val dir = pane.path ?: return
        val kept = if (side == Side.Local) Storage.reserved(app) else emptySet()
        val reserved = items.firstOrNull { paths(side).join(dir, it.name) in kept }
        when {
            reserved != null -> say("“${reserved.name}”是系统文件夹，不能改名或删除")
            !pane.folder.editable(items) -> say("需要管理员权限，只能复制，不能修改")
            else -> {
                message = ""
                ask = make(dir)
            }
        }
    }

    /** 名字不能用时说明原因，留在输入框里。 */
    fun rename(ask: Ask.Rename, typed: String) {
        val (side, dir, item) = ask
        val pane = pane(side)
        val name = typed.trim()
        if (name == item.name) return dismiss()
        nameProblem(name)?.let { return say(it) }
        val taken = pane.path == dir && pane.folder.items.any { it.name != item.name && it.name.equals(name, ignoreCase = true) }
        if (taken) return say("已存在同名项目：$name")
        val from = paths(side).join(dir, item.name)
        val to = paths(side).join(dir, name)
        val started = manage(side, "正在重命名…", stoppable = false) {
            val old = localContents(side, listOf(from))
            browse(side, "rename", "dir" to dir, "name" to item.name, "to" to name)
            relocate(side) { paths(side).relocate(it, from, to) ?: it }
            clip = clip?.let { clip ->
                if (clip.side != side || !paths(side).same(clip.dir, dir)) clip
                else clip.copy(items = clip.items.map { if (it.name == item.name) it.copy(name = name) else it })
            }
            changed(side, old + localContents(side, listOf(to)))
            say("已重命名为：$name")
            if (pane.path == dir) {
                if (item.name in pane.selected) pane.selected = pane.selected - item.name + name
                go(side, dir, remember = false, highlight = name)
            }
        }
        if (started) dismiss()
    }

    fun delete(ask: Ask.Delete) {
        val (side, dir, items) = ask
        val pane = pane(side)
        val gone = items.map { paths(side).join(dir, it.name) }
        val started = manage(side, "正在删除 ${items.size} 项…", stoppable = false) {
            val old = localContents(side, gone)
            val result = Outcome.parse(browse(side, "remove", "dir" to dir, "names" to names(items)))
            changed(side, old)
            if (result.failed == 0) forgetPaths(side, dir, items, gone)
            say(result.report("删除", items.first().name))
            if (pane.path == dir) refresh(side)
        }
        if (started) {
            dismiss()
            pane.selected -= items.map { it.name }.toSet()
        }
    }

    private fun names(items: List<FileItem>) = JSONArray(items.map { it.name })

    private suspend fun localContents(side: Side, paths: List<String>) =
        if (side == Side.Remote) emptyList() else withContext(Dispatchers.IO) { paths.flatMap(Storage::contents) }

    private fun changed(side: Side, files: List<String>) {
        if (side == Side.Local) scope.launch(Dispatchers.IO) { Storage.scan(app, files) }
    }

    /** 收藏、返回记录和剪贴板里的路径跟着改名。 */
    private fun relocate(side: Side, move: (String) -> String) {
        editFavorites(side) { it.map(move) }
        val pane = pane(side)
        pane.history.indices.forEach { pane.history[it] = move(pane.history[it]) }
        clip = clip?.let { if (it.side == side) it.copy(dir = move(it.dir)) else it }
        // 改名期间已经进到里面去了
        pane.path = pane.path?.let(move)
    }

    private fun forgetPaths(side: Side, dir: String, items: List<FileItem>, gone: List<String>) {
        val style = paths(side)
        fun lost(path: String) = gone.any { style.relocate(path, it, "") != null }
        editFavorites(side) { list -> list.filterNot(::lost) }
        pane(side).history.removeAll(::lost)
        clip = clip?.let { clip ->
            val names = items.map { it.name }.toSet()
            when {
                clip.side != side -> clip
                lost(clip.dir) -> null
                !style.same(clip.dir, dir) -> clip
                else -> clip.copy(items = clip.items.filter { it.name !in names }).takeIf { it.items.isNotEmpty() }
            }
        }
    }

    private fun editFavorites(side: Side, edit: (List<String>) -> List<String>) {
        val now = edit(favorites(side))
        if (now == favorites(side)) return
        favorites = favorites + (side to now)
        app.prefs.saveFavorites(device?.id.takeIf { side == Side.Remote }, now)
    }

    /** 开始一件管理操作。上一件还没做完时只提示，返回 false。 */
    private fun manage(side: Side, label: String, stoppable: Boolean, act: suspend () -> Unit): Boolean {
        if (work != null) {
            say("请等当前操作完成")
            return false
        }
        val mine = Work(side, label, stoppable)
        work = mine
        working = scope.launch {
            // 很快就能做完的不必启动后台服务
            val slow = launch { delay(1_000); keepAlive() }
            try {
                attempt(::say) { act() }
            } finally {
                slow.cancel()
                if (work === mine) work = null
            }
        }
        return true
    }

    fun pause(id: Long? = null) = send("pause", "id" to id)
    fun resume(id: Long? = null) = send("resume", "id" to id)
    fun cancel(id: Long? = null) = send("cancel", "id" to id)
    fun remove(id: Long? = null) = send("remove", "id" to id)

    fun reconnect() {
        val target = device ?: return
        // 没能打开的重新打开，断了的马上再连
        if (running?.isActive == true) send("reconnect") else open(target)
    }

    fun resolve(conflict: Conflict, decision: String, always: Boolean) {
        queue = queue.copy(conflict = null)
        send("resolve", "conflict" to conflict.id, "decision" to decision, "always" to always)
    }

    /** 在本机栏里找到这个任务的文件。 */
    fun locate(task: TransferTask) {
        val path = task.local?.takeIf { task.locatable } ?: return
        go(Side.Local, path.substringBeforeLast('/'), highlight = path.substringAfterLast('/')) {
            if (local.folder.items.none { it.name == local.highlight }) say("找不到这个文件，可能已被移动或删除")
        }
        side = Side.Local
        expanded = false
    }

    /** 点系统返回时依次收起浮层，都没有时返回 false。 */
    fun stepBack(wide: Boolean): Boolean {
        val panes = if (wide) listOf(local, remote) else listOf(pane(side))
        when {
            expanded -> expanded = false
            panes.any { it.selected.isNotEmpty() } -> panes.forEach { it.selected = emptySet() }
            panes.any { it.filter != null || it.naming } -> panes.forEach { it.filter = null; it.naming = false }
            else -> return !wide && back(side)
        }
        return true
    }
}

internal fun GgycApp.filesIntent(device: Device): Intent =
    Intent(this, FilesActivity::class.java).putExtra(FilesActivity.ID, device.id).putExtra(FilesActivity.NAME, device.name)
