package io.ggyc.android

import org.json.JSONObject
import java.text.SimpleDateFormat
import java.util.Calendar
import java.util.Date
import java.util.Locale
import kotlin.math.max

// 文件传输里不依赖界面的部分：路径、排序筛选、格式化、队列概要。

internal enum class Side { Remote, Local }

internal data class FileItem(
    val name: String, val dir: Boolean, val size: Long = 0, val mtime: Long = 0,
    /** 隐藏项，颜色淡一些。 */
    val dim: Boolean = false,
    /** 只读的文件夹，不能往里传。 */
    val locked: Boolean = false,
    /** “此电脑”里的盘符有自己的路径，其余由所在目录拼出来。 */
    val path: String? = null,
)

internal data class Folder(val items: List<FileItem>, val files: Boolean = true, val folders: Boolean = true) {
    val locked get() = !files && !folders

    companion object {
        fun parse(json: JSONObject) = Folder(
            json.optJSONArray("entries").objects().map {
                FileItem(it.getString("name"), it.optBoolean("dir"), it.optLong("size"), it.optLong("mtime"),
                    it.optBoolean("dim"), it.optBoolean("locked"))
            },
            json.optBoolean("files", true), json.optBoolean("folders", true),
        )
    }
}

/** 改名和删除要求所在文件夹和选中的文件夹都能写。 */
internal fun Folder.editable(items: List<FileItem>) = !locked && items.isNotEmpty() && items.none { it.locked || it.path != null }

/** 复制下来等着粘贴的内容。 */
internal data class Clip(val side: Side, val dir: String, val items: List<FileItem>)

/** 等用户填新名字或确认的操作。 */
internal sealed interface Ask {
    val side: Side
    val dir: String

    data class Rename(override val side: Side, override val dir: String, val item: FileItem) : Ask
    data class Delete(override val side: Side, override val dir: String, val items: List<FileItem>) : Ask
}

/** 一批复制或删除的结果，某一项失败不影响其余的。 */
internal data class Outcome(val done: Int, val failed: Int, val reason: String) {
    fun report(verb: String, first: String) = when {
        failed == 0 -> "已$verb" + if (done == 1) "：$first" else " $done 项"
        done + failed == 1 -> reason
        else -> "$failed 项没能$verb（$reason），其余 $done 项已完成"
    }

    companion object {
        fun parse(json: JSONObject) = Outcome(json.optInt("done"), json.optInt("failed"), json.text("reason"))
    }
}

/** 改名时默认选中的部分，不含扩展名。 */
internal fun FileItem.stem() = name.lastIndexOf('.').takeIf { it > 0 && !dir } ?: name.length

internal data class Place(val label: String, val path: String)

/** 面包屑的一段：显示的字和点了跳到哪。 */
internal data class Crumb(val label: String, val path: String)

/** 一侧的路径写法。根的上级是 null。 */
internal interface PathStyle {
    fun normalize(raw: String): String
    fun join(dir: String, name: String): String
    fun crumbs(path: String): List<Crumb>
    fun same(a: String, b: String): Boolean
    fun parent(path: String): String?
    fun separator(path: String): Char

    /** [from] 变成 [to] 以后，它自己和里面的路径变成什么。不相干的路径返回 null。 */
    fun relocate(path: String, from: String, to: String): String? = when {
        same(path, from) -> to
        path.getOrNull(from.length) == separator(from) && same(path.take(from.length), from) -> to + path.drop(from.length)
        else -> null
    }

    fun leaf(path: String) = crumbs(path).lastOrNull()?.label.orEmpty()
}

/** Windows 电脑的路径，空字符串表示“此电脑”。规则与桌面端一致。 */
internal object WindowsPaths : PathStyle {
    const val COMPUTER = "此电脑"
    override fun separator(path: String) = '\\'

    override fun normalize(raw: String): String {
        val text = raw.trim().trim('"').replace('/', '\\')
        if (text == COMPUTER) return ""
        val parts = text.split('\\').filter { it.isNotEmpty() }
        return when {
            text.startsWith("\\\\") && parts.isNotEmpty() -> "\\\\" + parts.joinToString("\\")
            parts.size == 1 && parts[0].length == 2 && parts[0].endsWith(':') -> parts[0].uppercase(Locale.ROOT) + "\\"
            else -> parts.joinToString("\\")
        }
    }

    override fun join(dir: String, name: String) = when {
        dir.isEmpty() -> name
        dir.endsWith('\\') -> dir + name
        else -> "$dir\\$name"
    }

    override fun crumbs(path: String): List<Crumb> {
        if (path.isEmpty()) return listOf(Crumb(COMPUTER, ""))
        val unc = path.startsWith("\\\\")
        val parts = path.split('\\').filter { it.isNotEmpty() }
        // 网络路径的根是“服务器\共享”，只有服务器名不能浏览
        val head = if (unc) "\\\\" + parts.take(2).joinToString("\\") else parts.first() + "\\"
        return parts.drop(if (unc) 2 else 1).runningFold(Crumb(if (unc) head else parts.first(), head)) { up, part ->
            Crumb(part, join(up.path, part))
        }
    }

    override fun same(a: String, b: String) = a.equals(b, ignoreCase = true)

    override fun parent(path: String): String? {
        if (path.isEmpty()) return null
        return crumbs(path).let { it.getOrNull(it.size - 2)?.path ?: "" }
    }

    fun isDrive(path: String) = path.length == 3 && path[0].isLetter() && path.endsWith(":\\")
}

/** 远端电脑的路径，写法看路径本身：`/` 开头的是 Mac，其余是 Windows。规则与桌面端一致。 */
internal object RemotePaths : PathStyle {
    private val mac = LocalPaths(emptyList())

    private fun of(path: String) = if (path.startsWith('/')) mac else WindowsPaths

    override fun normalize(raw: String) = raw.trim().trim('"').let { of(it).normalize(it) }
    override fun join(dir: String, name: String) = of(dir).join(dir, name)
    override fun crumbs(path: String) = of(path).crumbs(path)
    override fun same(a: String, b: String) = of(a).same(a, b)
    override fun parent(path: String) = of(path).parent(path)
    override fun separator(path: String) = of(path).separator(path)
}

/** 用 `/` 分隔的路径。[roots] 是手机上能浏览的几个存储位置，上级到它为止；没有时到 `/` 为止。 */
internal class LocalPaths(private val roots: List<Place>) : PathStyle {
    override fun separator(path: String) = '/'

    private fun root(path: String) = roots.filter { path == it.path || path.startsWith(it.path + "/") }.maxByOrNull { it.path.length }

    override fun normalize(raw: String): String {
        val text = raw.trim()
        roots.firstOrNull { it.label == text }?.let { return it.path }
        val parts = text.split('/').filter { it.isNotEmpty() }
        return if (text.startsWith('/')) "/" + parts.joinToString("/")
            else (listOfNotNull(roots.firstOrNull()?.path) + parts).joinToString("/")
    }

    override fun join(dir: String, name: String) = "${dir.trimEnd('/')}/$name"

    override fun crumbs(path: String): List<Crumb> {
        val root = root(path) ?: Place("/", "")
        return path.removePrefix(root.path).split('/').filter { it.isNotEmpty() }
            .runningFold(Crumb(root.label, root.path.ifEmpty { "/" })) { up, part -> Crumb(part, join(up.path, part)) }
    }

    override fun same(a: String, b: String) = a == b
    override fun parent(path: String) = crumbs(path).let { it.getOrNull(it.size - 2)?.path }
}

internal enum class SortKey(val title: String) { Name("名称"), Modified("日期"), Size("大小") }

internal data class Sort(val key: SortKey = SortKey.Name, val ascending: Boolean = true) {
    val label get() = key.title + if (ascending) " ↑" else " ↓"

    /** 手机上只有一个按钮：名称从头排，日期和大小先看最新、最大的。 */
    fun next() = SortKey.entries[(key.ordinal + 1) % SortKey.entries.size].let { Sort(it, it == SortKey.Name) }

    /** 平板上点表头：同一列换方向，换列按该列的默认方向。 */
    fun pick(column: SortKey) = if (column == key) copy(ascending = !ascending) else Sort(column, column == SortKey.Name)
}

/** 要显示的条目。文件夹始终在前，排序方向只影响同类之间。 */
internal fun List<FileItem>.arranged(filter: String, sort: Sort): List<FileItem> {
    val wanted = filter.trim().lowercase(Locale.ROOT)
    val byName = compareBy<FileItem> { it.name.lowercase(Locale.ROOT) }
    val order = when (sort.key) {
        SortKey.Name -> byName
        SortKey.Modified -> compareBy<FileItem> { it.mtime }.then(byName)
        SortKey.Size -> compareBy<FileItem> { it.size }.then(byName)
    }
    return filter { wanted.isEmpty() || wanted in it.name.lowercase(Locale.ROOT) }
        .sortedWith(compareByDescending<FileItem> { it.dir }.then(if (sort.ascending) order else order.reversed()))
}

internal fun nameProblem(name: String) = when {
    name.isBlank() -> "名称不能为空"
    name.any { it in "\\/:*?\"<>|" || it < ' ' } -> "名称不能包含 \\ / : * ? \" < > |"
    else -> null
}

/** 选择器给的名字可能带电脑上不能用的字符。 */
internal fun portableName(name: String?): String {
    val clean = name.orEmpty().map { if (it in "\\/:*?\"<>|" || it < ' ') '_' else it }.joinToString("").trimEnd('.', ' ')
    return clean.ifBlank { "文件" }
}

internal fun Long.sizeText(): String {
    fun at(unit: Double, digits: Int) = "%.${digits}f".format(Locale.ROOT, this / unit)
    return when {
        this < 1 shl 10 -> "$this B"
        this < 1 shl 20 -> at(1024.0, 1) + " KB"
        this < 100L shl 20 -> at(1048576.0, 2) + " MB"
        this < 1L shl 30 -> at(1048576.0, 1) + " MB"
        else -> at(1073741824.0, 2) + " GB"
    }
}

/** 今年的写到分钟，更早的只写日期。 */
internal fun Long.fileTime(now: Long = System.currentTimeMillis()): String {
    if (this <= 0) return "—"
    fun year(ms: Long) = Calendar.getInstance().apply { timeInMillis = ms }.get(Calendar.YEAR)
    val pattern = if (year(this) == year(now)) "MM/dd HH:mm" else "yyyy/MM/dd"
    return SimpleDateFormat(pattern, Locale.ROOT).format(Date(this))
}

internal fun Long.remainingText() = max(1, this).let { s ->
    when {
        s < 60 -> "剩余 $s 秒"
        s < 3600 -> "剩余 ${s / 60} 分 ${s % 60} 秒"
        else -> "剩余 ${s / 3600} 小时 ${s % 3600 / 60} 分"
    }
}

internal enum class FileKind { Folder, Image, Video, Audio, Pdf, Text, Archive, App, Other }

internal fun FileItem.kind() = if (dir) FileKind.Folder else fileKind(name)

internal fun fileKind(name: String) = when (name.substringAfterLast('.', "").lowercase(Locale.ROOT)) {
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "heic", "heif", "avif", "svg", "raw", "dng" -> FileKind.Image
    "mp4", "mkv", "mov", "avi", "webm", "m4v", "wmv", "flv", "3gp" -> FileKind.Video
    "mp3", "flac", "wav", "m4a", "aac", "ogg", "opus", "wma" -> FileKind.Audio
    "pdf" -> FileKind.Pdf
    "txt", "md", "csv", "json", "xml", "log", "ini", "yaml", "yml", "toml", "html",
    "doc", "docx", "xls", "xlsx", "ppt", "pptx" -> FileKind.Text
    "zip", "7z", "rar", "gz", "tar", "xz", "bz2", "zst" -> FileKind.Archive
    "exe", "msi", "apk", "bat", "ps1", "dll" -> FileKind.App
    else -> FileKind.Other
}

internal enum class TaskPhase {
    Waiting, Preparing, Checking, Running, Paused, Interrupted, Failed, Done, Cancelled;

    val active get() = this == Preparing || this == Checking || this == Running
    /** 正在传或在排队，离开页面会被中断。 */
    val pausable get() = active || this == Waiting
    val resumable get() = this == Paused || this == Interrupted || this == Failed
    val finished get() = this == Done || this == Cancelled
}

internal data class TransferTask(
    val id: Long, val upload: Boolean, val name: String, val dir: Boolean, val phase: TaskPhase,
    val dest: String = "", val local: String? = null, val reason: String = "", val done: Long = 0, val total: Long = 0,
    val fraction: Float = 0f, val filesDone: Int = 0, val filesTotal: Int = 0, val speed: Long = 0,
    val remaining: Long? = null, val restarted: Boolean = false, val past: Boolean = false,
) {
    /** 选择器给的文件没有路径，不能在本机栏里定位。 */
    val locatable get() = local?.startsWith('/') == true

    val status: String get() = when (phase) {
        TaskPhase.Waiting -> "等待中"
        TaskPhase.Preparing -> "正在准备"
        TaskPhase.Checking -> "正在核对已传部分"
        TaskPhase.Running -> listOfNotNull("${speed.sizeText()}/s", remaining?.remainingText()).joinToString(" · ")
        TaskPhase.Paused -> "已暂停"
        TaskPhase.Interrupted -> "连接中断"
        TaskPhase.Failed -> reason.ifEmpty { "传输失败" }
        TaskPhase.Done -> if (upload) "已发送" else "已接收"
        TaskPhase.Cancelled -> "已取消"
    } + if (restarted && !phase.finished) " · 已重新开始" else ""

    companion object {
        fun parse(json: JSONObject) = TransferTask(
            json.getLong("id"), json.optBoolean("upload"), json.getString("name"), json.optBoolean("dir"),
            TaskPhase.entries.firstOrNull { it.name.equals(json.text("state"), ignoreCase = true) } ?: TaskPhase.Waiting,
            json.text("dest"), json.text("local").ifEmpty { null }, json.text("reason"), json.optLong("done"), json.optLong("total"),
            json.optDouble("fraction", 0.0).toFloat(), json.optInt("files_done"), json.optInt("files_total"), json.optLong("speed"),
            if (json.isNull("remaining")) null else json.optLong("remaining"), json.optBoolean("restarted"), json.optBoolean("past"),
        )
    }
}

internal data class FileStamp(val size: Long, val mtime: Long) {
    companion object {
        fun parse(json: JSONObject) = FileStamp(json.optLong("size"), json.optLong("mtime"))
    }
}

/** 等用户决定的同名文件。 */
internal data class Conflict(val id: Long, val upload: Boolean, val rel: String, val source: FileStamp, val existing: FileStamp) {
    companion object {
        fun parse(json: JSONObject) = Conflict(
            json.getLong("id"), json.optBoolean("upload"), json.getString("rel"),
            FileStamp.parse(json.getJSONObject("source")), FileStamp.parse(json.getJSONObject("existing")),
        )
    }
}

internal enum class QueueTone { Active, Broken, Paused, Done, Idle }

internal data class TransferQueue(
    val tasks: List<TransferTask> = emptyList(), val conflict: Conflict? = null,
    val up: Long = 0, val down: Long = 0, val fraction: Float = 0f,
) {
    val busy get() = tasks.any { it.phase.pausable }
    val unfinished get() = tasks.count { !it.phase.finished }
    val filesDone get() = tasks.filter { it.phase == TaskPhase.Done }.sumOf { it.filesDone }

    /** 没传完的在前，按加入顺序；已结束的从新到旧。 */
    val ordered get() = tasks.filter { !it.phase.finished } + tasks.filter { it.phase.finished }.asReversed()

    /** 贴底抽屉右侧的一句话。 */
    val summary: Pair<QueueTone, String> get() = when {
        tasks.any { it.phase.active } -> QueueTone.Active to "正在传输 · ${(fraction * 100).toInt()}%"
        tasks.any { it.phase == TaskPhase.Interrupted || it.phase == TaskPhase.Failed } -> QueueTone.Broken to "有未完成文件"
        tasks.any { it.phase == TaskPhase.Paused } -> QueueTone.Paused to "有未完成文件"
        tasks.any { it.phase == TaskPhase.Waiting } -> QueueTone.Active to "等待传输"
        filesDone > 0 -> QueueTone.Done to "已传输 $filesDone 个文件"
        else -> QueueTone.Idle to "暂无任务"
    }

    companion object {
        fun parse(json: JSONObject) = TransferQueue(
            json.optJSONArray("tasks").objects().map(TransferTask::parse),
            json.optJSONObject("conflict")?.let(Conflict::parse),
            json.optLong("up"), json.optLong("down"), json.optDouble("fraction", 0.0).toFloat(),
        )
    }
}

internal sealed interface FileLink {
    data class Connecting(val text: String) : FileLink
    data object Connected : FileLink
    data class Lost(val reason: String, val retrying: Boolean) : FileLink

    companion object {
        fun parse(json: JSONObject) = when (json.text("state")) {
            "connected" -> Connected
            "lost" -> Lost(json.text("text"), json.optBoolean("retrying"))
            else -> Connecting(json.text("text"))
        }
    }
}
