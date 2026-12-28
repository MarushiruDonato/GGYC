package io.ggyc.android

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

class FileModelsTest {
    private val phone = LocalPaths(listOf(Place("手机存储", "/storage/emulated/0"), Place("SD 卡", "/storage/1A2B-3C4D")))

    @Test
    fun windowsPathsAreCleanedUp() {
        mapOf(
            "d:" to "D:\\", "D:/a/b/" to "D:\\a\\b", " \"C:\\Program Files\" " to "C:\\Program Files",
            "\\\\nas\\share\\\\x" to "\\\\nas\\share\\x", "此电脑" to "", "" to "",
        ).forEach { (raw, wanted) -> assertEquals(raw, wanted, WindowsPaths.normalize(raw)) }
    }

    @Test
    fun windowsParentsStopAtThisComputer() {
        assertEquals("D:\\", WindowsPaths.parent("D:\\a"))
        assertEquals("", WindowsPaths.parent("D:\\"))
        assertNull(WindowsPaths.parent(""))
        // 只有服务器名的地址浏览不了，共享文件夹的上级直接是此电脑
        assertEquals("\\\\nas\\share", WindowsPaths.parent("\\\\nas\\share\\x"))
        assertEquals("", WindowsPaths.parent("\\\\nas\\share"))
    }

    @Test
    fun windowsCrumbsLeadBackToEachFolder() {
        assertEquals(
            listOf(Crumb("D:", "D:\\"), Crumb("a", "D:\\a"), Crumb("b", "D:\\a\\b")), WindowsPaths.crumbs("D:\\a\\b"),
        )
        assertEquals("D:\\a", WindowsPaths.join("D:\\", "a"))
        assertTrue(WindowsPaths.same("D:\\Work", "d:\\work"))
    }

    /** 从 Mac 下载曾经用反斜杠拼路径，对方报文件不存在。 */
    @Test
    fun remotePathsFollowTheOtherComputer() {
        val paths: PathStyle = RemotePaths
        assertEquals("/Users/a/Desktop", paths.normalize(" /Users/a//Desktop/ "))
        assertEquals("/Users/a/x.wav", paths.join("/Users/a", "x.wav"))
        assertEquals("/a", paths.join("/", "a"))
        assertEquals(listOf(Crumb("/", "/"), Crumb("Users", "/Users"), Crumb("a", "/Users/a")), paths.crumbs("/Users/a"))
        assertEquals("/Users", paths.parent("/Users/a"))
        assertNull(paths.parent("/"))
        assertFalse(paths.same("/Users/a", "/Users/A"))
        assertEquals("/new/a", paths.relocate("/old/a", "/old", "/new"))
        assertNull(paths.relocate("/old\\a", "/old", "/new"))

        assertEquals("D:\\a", paths.normalize("D:/a"))
        assertEquals("D:\\a\\b", paths.join("D:\\a", "b"))
        assertEquals("D:\\", paths.parent("D:\\a"))
        assertEquals("", paths.parent("D:\\"))
        assertTrue(paths.same("D:\\Work", "d:\\work"))
        assertEquals("D:\\new\\a", paths.relocate("D:\\old\\a", "D:\\old", "D:\\new"))
    }

    @Test
    fun phonePathsStayInsideTheStorage() {
        val download = "/storage/emulated/0/Download"
        assertEquals(download, phone.normalize("$download/"))
        assertEquals(download, phone.normalize("Download"))
        assertEquals("/storage/1A2B-3C4D", phone.normalize("SD 卡"))
        assertEquals(listOf("手机存储", "Download"), phone.crumbs(download).map { it.label })
        assertEquals("/storage/emulated/0", phone.parent(download))
        assertNull(phone.parent("/storage/emulated/0"))
        assertNull(phone.parent("/storage/1A2B-3C4D"))
    }

    @Test
    fun pathsFollowARenamedFolder() {
        assertEquals("D:\\new", WindowsPaths.relocate("d:\\OLD", "D:\\old", "D:\\new"))
        assertEquals("D:\\new\\a", WindowsPaths.relocate("D:\\old\\a", "D:\\old", "D:\\new"))
        // 只是开头相同的名字不受影响
        assertNull(WindowsPaths.relocate("D:\\old2", "D:\\old", "D:\\new"))
        assertNull(phone.relocate("/storage/emulated/0/a1/b", "/storage/emulated/0/a", "/storage/emulated/0/c"))
        assertEquals("/s/c/b", phone.relocate("/s/a/b", "/s/a", "/s/c"))
    }

    @Test
    fun onlyWritableItemsCanBeEdited() {
        val file = FileItem("a.txt", false)
        val folder = Folder(listOf(file))
        assertTrue(folder.editable(listOf(file, FileItem("b", true))))
        assertFalse(folder.editable(emptyList()))
        assertFalse(folder.editable(listOf(file, FileItem("b", true, locked = true))))
        assertFalse(folder.editable(listOf(FileItem("C:", true, path = "C:\\"))))
        assertFalse(folder.copy(files = false, folders = false).editable(listOf(file)))
    }

    @Test
    fun renamingSelectsTheNameWithoutItsExtension() {
        mapOf("a.tar.gz" to 5, "README" to 6, ".nomedia" to 8).forEach { (name, end) -> assertEquals(name, end, FileItem(name, false).stem()) }
        assertEquals(4, FileItem("v1.2", true).stem())
    }

    @Test
    fun batchResultsAreExplained() {
        assertEquals("已删除：a.txt", Outcome(1, 0, "").report("删除", "a.txt"))
        assertEquals("已粘贴 3 项", Outcome(3, 0, "").report("粘贴", "a.txt"))
        assertEquals("没有权限", Outcome(0, 1, "没有权限").report("删除", "a.txt"))
        assertEquals("1 项没能删除（没有权限），其余 2 项已完成", Outcome(2, 1, "没有权限").report("删除", "a.txt"))
    }

    @Test
    fun foldersComeFirstWhateverTheOrder() {
        val items = listOf(
            FileItem("b.txt", false, 5, 30), FileItem("Z", true, 0, 10), FileItem("A.txt", false, 9, 20), FileItem("m", true, 0, 40),
        )
        fun names(sort: Sort, filter: String = "") = items.arranged(filter, sort).map { it.name }
        assertEquals(listOf("m", "Z", "A.txt", "b.txt"), names(Sort()))
        assertEquals(listOf("Z", "m", "b.txt", "A.txt"), names(Sort(ascending = false)))
        assertEquals(listOf("m", "Z", "b.txt", "A.txt"), names(Sort(SortKey.Modified, false)))
        assertEquals(listOf("A.txt", "b.txt"), names(Sort(), " TXT "))
    }

    @Test
    fun sortButtonCyclesAndHeadersFlip() {
        val seen = generateSequence(Sort()) { it.next() }.take(4).map { it.label }.toList()
        assertEquals(listOf("名称 ↑", "日期 ↓", "大小 ↓", "名称 ↑"), seen)
        assertEquals(Sort(SortKey.Name, false), Sort().pick(SortKey.Name))
        assertEquals(Sort(SortKey.Size, false), Sort().pick(SortKey.Size))
    }

    @Test
    fun namesFromPickersWorkOnTheComputer() {
        assertEquals("会议 10_30_.jpg", portableName("会议 10:30?.jpg"))
        assertEquals("文件", portableName(" . "))
        assertEquals("文件", portableName(null))
        assertNotNull(nameProblem("a/b"))
        assertNotNull(nameProblem("  "))
        assertNull(nameProblem("新建 文件夹"))
    }

    @Test
    fun sizesAndTimesReadNaturally() {
        assertEquals(listOf("512 B", "74.7 KB", "1.45 MB", "286.4 MB", "2.00 GB"),
            listOf(512L, 76_493L, 1_520_435L, 300_312_166L, 2L shl 30).map { it.sizeText() })
        assertEquals("剩余 45 秒", 45L.remainingText())
        assertEquals("剩余 2 分 5 秒", 125L.remainingText())
        assertEquals("剩余 1 小时 1 分", 3_670L.remainingText())
        assertEquals("—", 0L.fileTime())
    }

    private fun task(id: Long, state: String, extra: String = "") =
        """{"id":$id,"upload":true,"name":"a.zip","state":"$state","files_done":2,"files_total":3$extra}"""

    private fun queue(vararg tasks: String) = TransferQueue.parse(JSONObject("""{"tasks":[${tasks.joinToString()}],"fraction":0.446}"""))

    @Test
    fun drawerShowsTheMostUrgentState() {
        fun summary(vararg states: String) = queue(*states.mapIndexed { i, s -> task(i.toLong(), s) }.toTypedArray()).summary
        assertEquals(QueueTone.Active to "正在传输 · 44%", summary("paused", "running", "interrupted"))
        assertEquals(QueueTone.Broken to "有未完成文件", summary("paused", "failed", "waiting"))
        assertEquals(QueueTone.Paused to "有未完成文件", summary("paused", "done"))
        assertEquals(QueueTone.Active to "等待传输", summary("waiting", "done"))
        assertEquals(QueueTone.Done to "已传输 4 个文件", summary("done", "done", "cancelled"))
        assertEquals(QueueTone.Idle to "暂无任务", summary("cancelled"))
    }

    @Test
    fun taskStatusExplainsWhatHappened() {
        val tasks = queue(
            task(1, "running", ""","speed":1048576,"remaining":5"""), task(2, "running", ""","speed":0,"remaining":null"""),
            task(3, "failed", ""","reason":"磁盘空间不足""""), task(4, "paused", ""","restarted":true"""),
            task(5, "done", ""","local":"content://media/1""""),
        ).tasks
        assertEquals(
            listOf("1.00 MB/s · 剩余 5 秒", "0 B/s", "磁盘空间不足", "已暂停 · 已重新开始", "已发送"), tasks.map { it.status },
        )
        // 选择器给的文件没有所在文件夹，不能定位
        assertFalse(tasks[4].locatable)
    }

    @Test
    fun finishedTasksFollowTheOpenOnes() {
        val ids = queue(task(1, "done"), task(2, "waiting"), task(3, "cancelled"), task(4, "running")).ordered.map { it.id }
        assertEquals(listOf(2L, 4L, 3L, 1L), ids)
    }

    @Test
    fun linkStateIsRead() {
        assertEquals(FileLink.Connected, FileLink.parse(JSONObject("""{"state":"connected"}""")))
        assertEquals(FileLink.Lost("对方已离线", true), FileLink.parse(JSONObject("""{"state":"lost","text":"对方已离线","retrying":true}""")))
        assertEquals(FileLink.Connecting("正在联系对方…"), FileLink.parse(JSONObject("""{"state":"connecting","text":"正在联系对方…"}""")))
    }
}
