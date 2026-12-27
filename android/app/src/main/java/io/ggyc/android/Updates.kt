package io.ggyc.android

import android.app.Activity
import android.content.Intent
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.os.Build
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.FileProvider
import androidx.core.content.pm.PackageInfoCompat
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONArray

internal const val REPO = "https://github.com/MarushiruDonato/GGYC"
private const val RELEASES = "https://api.github.com/repos/MarushiruDonato/GGYC/releases?per_page=20"
private const val HOUR = 3_600_000L

/** 隔多久自动检查一次更新。 */
internal enum class UpdateEvery(val title: String, val days: Int?) {
    Day("每天", 1), Week("每周", 7), Never("仅手动", null)
}

internal data class Version(val major: Int, val minor: Int, val patch: Int) : Comparable<Version> {
    override fun compareTo(other: Version) = compareValuesBy(this, other, Version::major, Version::minor, Version::patch)
    override fun toString() = "$major.$minor.$patch"

    companion object {
        /** 只认 `1.2.3` 和 `v1.2.3`，与桌面端一致。 */
        fun parse(text: String): Version? {
            val parts = text.removePrefix("v").split('.').map { part ->
                part.takeIf { it.isNotEmpty() && it.all { c -> c in '0'..'9' } }?.toIntOrNull() ?: return null
            }
            return if (parts.size == 3) Version(parts[0], parts[1], parts[2]) else null
        }
    }
}

/** 带 Android 安装包的发布。[size] 是 0 表示还不知道大小。 */
internal data class Release(val version: Version, val size: Long = 0) {
    val page get() = "$REPO/releases/tag/v$version"
    val name get() = "GGYC-Android-$version.apk"
    val url get() = "$REPO/releases/download/v$version/$name"
    val checksum get() = "$url.sha256"

    companion object {
        /** 接口返回里版本号最大的正式版。同时附带安装包和校验文件的才算。 */
        fun latest(json: String): Release? = JSONArray(json).objects()
            .filter { !it.optBoolean("draft") && !it.optBoolean("prerelease") }
            .mapNotNull { item ->
                val release = Release(Version.parse(item.text("tag_name")) ?: return@mapNotNull null)
                val assets = item.optJSONArray("assets").objects()
                val apk = assets.find { it.text("name") == release.name } ?: return@mapNotNull null
                if (assets.none { it.text("name") == "${release.name}.sha256" }) return@mapNotNull null
                release.copy(size = apk.optLong("size"))
            }.maxByOrNull { it.version }

        /** 订阅里的版本，从新到旧。订阅不含附件信息，有没有安装包要另外确认。 */
        fun feed(atom: String): List<Release> = Regex("""/releases/tag/(v[0-9.]+)["<\s]""").findAll(atom)
            .mapNotNull { Version.parse(it.groupValues[1]) }.distinct().sortedDescending().map { Release(it) }.toList()

        /** `.sha256` 文件的内容是「哈希值  文件名」。 */
        fun hash(text: String): String {
            val hash = text.trim().substringBefore(' ').lowercase()
            check(hash.length == 64 && hash.all { it in '0'..'9' || it in 'a'..'f' }) { "校验文件格式不对" }
            return hash
        }
    }
}

/**
 * 还要等多久才自动检查，0 是现在就该查，null 是不自动查。
 * [checked] 和 [failed] 是上次成功、失败的时间，0 为没有过。手机时间被调回去时按没查过算。
 */
internal fun untilCheck(now: Long, checked: Long, failed: Long, every: UpdateEvery): Long? {
    val days = every.days ?: return null
    fun left(from: Long, interval: Long) = if (from in 1..now) (from + interval - now).coerceAtLeast(0) else 0
    return maxOf(left(checked, days * 24 * HOUR), left(failed, HOUR))
}

internal sealed interface UpdateState {
    data object Idle : UpdateState
    data object Checking : UpdateState
    data object Latest : UpdateState
    /** 还没有发布过 Android 安装包。 */
    data object Unpublished : UpdateState
    /** 手动检查失败。自动检查失败只记日志。 */
    data class Failed(val reason: String) : UpdateState
    sealed interface Found : UpdateState { val release: Release }
    data class Available(override val release: Release) : Found
    data class Downloading(override val release: Release) : Found
    data class Ready(override val release: Release, val file: File) : Found
    data class Broken(override val release: Release, val reason: String) : Found
}

/** 下载来源。测试换成内存里的，不访问网络。 */
internal fun interface UpdateSource {
    class Response(val body: InputStream, val length: Long, private val end: () -> Unit = {}) : AutoCloseable {
        override fun close() { body.close(); end() }
    }

    /** 地址不存在时返回 null，其他失败抛出异常。 */
    fun open(url: String): Response?
}

private val web = UpdateSource { url ->
    val connection = URL(url).openConnection() as HttpURLConnection
    try {
        connection.connectTimeout = 15_000
        connection.readTimeout = 30_000
        connection.setRequestProperty("User-Agent", "GGYC-Android/${BuildConfig.VERSION_NAME}")
        when (val code = connection.responseCode) {
            200 -> UpdateSource.Response(connection.inputStream, connection.contentLengthLong, connection::disconnect)
            404 -> { connection.disconnect(); null }
            else -> error("GitHub 返回 $code")
        }
    } catch (e: Exception) {
        connection.disconnect()
        throw e
    }
}

/**
 * 检查、下载并核对新版本，最后交给系统安装器。应用持有一个，切换页面不中断下载。
 * 只在主界面打开时自动检查，不在后台唤醒手机。
 */
internal class Updates(
    private val app: GgycApp,
    private val source: UpdateSource = web,
    private val current: Version = requireNotNull(Version.parse(BuildConfig.VERSION_NAME)),
) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val dir = File(app.cacheDir, "updates")
    private var job: Job? = null
    private var failed = 0L
    /** 自动检查还没结束时，用户又点了检查。 */
    private var asked = false
    /** 开着的主界面数。从通知回来时，新旧两个界面会短暂重叠。 */
    private var screens = 0
    val visible get() = screens > 0
    var state by mutableStateOf<UpdateState>(UpdateState.Idle)
        private set
    var done by mutableLongStateOf(0)
        private set
    /** 下载进度，还不知道大小时为空。 */
    val fraction: Float?
        get() = (state as? UpdateState.Found)?.release?.size?.takeIf { it > 0 }?.let { (done.toFloat() / it).coerceIn(0f, 1f) }
    /** 弹窗开着。 */
    var showing by mutableStateOf(false)
        private set
    /** 弹窗开着时下载完，直接打开系统安装器，不用再点一次。 */
    var launch by mutableStateOf(false)
        private set

    /** 主界面打开期间运行。 */
    suspend fun watch(every: UpdateEvery) {
        screens++
        if (state !is UpdateState.Downloading) UpdateService.dismiss(app)
        try {
            schedule(every)
            awaitCancellation()
        } finally {
            screens--
        }
    }

    private suspend fun schedule(every: UpdateEvery) {
        restore()
        // 先让界面和设备状态加载完
        delay(3_000)
        withContext(Dispatchers.IO) { clean() }
        while (true) {
            val wait = untilCheck(System.currentTimeMillis(), app.prefs.updateChecked, failed, every) ?: return
            if (wait == 0L && job?.isActive != true && !showing && state !is UpdateState.Ready) check(manual = false)
            // 手机时间可能会变，至少每小时重新算一次
            delay(wait.coerceIn(60_000L, HOUR))
        }
    }

    /** 用户已经同意更新，但还没装完应用就被系统结束了，这次打开时接着来。 */
    private suspend fun restore() {
        val version = app.prefs.updatePending?.let(Version::parse) ?: return
        if (version <= current) {
            app.prefs.updatePending = null
            return
        }
        if (state != UpdateState.Idle) return
        // 核对过哈希的文件才会用这个名字
        val file = File(dir, Release(version).name)
        val ready = withContext(Dispatchers.IO) { file.exists() && runCatching { verify(file) }.isSuccess }
        if (state != UpdateState.Idle) return
        if (ready) {
            state = UpdateState.Ready(Release(version, file.length()), file)
            showing = true
        } else check(manual = false)
    }

    fun check(manual: Boolean) {
        if (state == UpdateState.Checking && manual) asked = true
        if (job?.isActive == true) return
        asked = manual
        val before = state
        state = UpdateState.Checking
        job = scope.launch {
            attempt({
                failed = System.currentTimeMillis()
                app.record("检查更新失败 · $it")
                state = if (asked) UpdateState.Failed(it) else before
            }) {
                val latest = withContext(Dispatchers.IO) { explained { latest() } }
                app.prefs.updateChecked = System.currentTimeMillis()
                failed = 0
                app.record("检查更新 · ${latest?.version ?: "没有安装包"}")
                state = when {
                    latest == null -> UpdateState.Unpublished
                    latest.version <= current -> UpdateState.Latest
                    else -> UpdateState.Available(latest)
                }
                // 同意过的版本已经装上，或者被撤回了
                if (state !is UpdateState.Available) app.prefs.updatePending = null
                if (state is UpdateState.Available && (asked || app.prefs.updateSkipped != latest?.version.toString())) showing = true
            }
        }
    }

    /** 匿名调用接口每小时限 60 次，共用出口的网络很容易用完，这时改读订阅。 */
    private fun latest(): Release? {
        val refused = try {
            return Release.latest(requireNotNull(read(RELEASES)) { "GitHub 返回 404" })
        } catch (e: Exception) { e }
        val feed = try { read("$REPO/releases.atom") } catch (_: Exception) { null } ?: throw refused
        // 查到不比当前新的就停，不用再确认有没有安装包
        return Release.feed(feed).firstOrNull { it.version <= current || read(it.checksum) != null }
    }

    /** 系统给的读写错误是英文，换成用户看得懂的。 */
    private inline fun <T> explained(block: () -> T): T = try {
        block()
    } catch (e: IOException) {
        val full = generateSequence<Throwable>(e) { it.cause }.any { it.message.orEmpty().contains("ENOSPC") }
        throw IllegalStateException(if (full) "手机存储空间不足" else "网络连接失败，请检查网络后重试", e)
    }

    private fun read(url: String) = source.open(url)?.use { it.body.readBytes().decodeToString() }

    fun show() {
        if (state is UpdateState.Found) showing = true
    }

    /** 稍后：下次自动检查时再提醒。下载不受影响。 */
    fun hide() {
        if (state !is UpdateState.Downloading) app.prefs.updatePending = null
        showing = false
        launch = false
    }

    /** 不再自动提醒这个版本。手动检查仍会显示。 */
    fun skip() {
        app.prefs.updateSkipped = (state as? UpdateState.Found)?.release?.version?.toString()
        hide()
    }

    fun download() {
        val release = (state as? UpdateState.Found)?.release ?: return
        if (job?.isActive == true) return
        done = 0
        app.prefs.updatePending = release.version.toString()
        app.prefs.updateSkipped = null
        state = UpdateState.Downloading(release)
        UpdateService.start(app)
        job = scope.launch {
            attempt({
                app.record("下载更新失败 · $it")
                state = UpdateState.Broken(release, it)
                showing = true
            }) {
                val file = withContext(Dispatchers.IO) { explained { fetch(release).also(::verify) } }
                app.record("更新已下载 · ${release.version}")
                launch = showing
                showing = true
                state = UpdateState.Ready(release, file)
            }
        }
    }

    fun cancel() {
        state = UpdateState.Available(stop() ?: return)
        hide()
    }

    /** 系统不让继续下载。 */
    fun interrupt(reason: String) {
        state = UpdateState.Broken(stop() ?: return, reason)
        showing = true
    }

    private fun stop(): Release? {
        val release = (state as? UpdateState.Downloading)?.release ?: return null
        job?.cancel()
        // 旧任务可能还卡在读网络，它用自己的临时文件，不影响重新下载
        job = null
        return release
    }

    private suspend fun fetch(release: Release): File = withContext(Dispatchers.IO) {
        val expected = Release.hash(requireNotNull(read(release.checksum)) { "这个版本没有附带校验文件" })
        val file = File(dir, release.name)
        if (file.exists() && hash(file) == expected) return@withContext file
        dir.mkdirs()
        val part = File.createTempFile("download", ".part", dir)
        try {
            val digest = MessageDigest.getInstance("SHA-256")
            requireNotNull(source.open(release.url)) { "这个版本没有附带安装包" }.use { response ->
                val total = if (response.length > 0) response.length else release.size
                var copied = 0L
                part.outputStream().use { out ->
                    val buffer = ByteArray(64 * 1024)
                    while (true) {
                        val n = response.body.read(buffer)
                        ensureActive()
                        if (n < 0) break
                        out.write(buffer, 0, n)
                        digest.update(buffer, 0, n)
                        copied += n
                        done = copied
                    }
                }
                check(total <= 0 || copied == total) { "下载不完整，请重试" }
            }
            check(digest.digest().hex() == expected) { "安装包校验不通过，可能下载出错或被篡改" }
            check(part.renameTo(file)) { "保存安装包失败" }
            file
        } finally {
            part.delete()
        }
    }

    private fun hash(file: File): String {
        val digest = MessageDigest.getInstance("SHA-256")
        file.inputStream().use { input ->
            val buffer = ByteArray(64 * 1024)
            while (true) {
                val n = input.read(buffer)
                if (n < 0) break
                digest.update(buffer, 0, n)
            }
        }
        return digest.digest().hex()
    }

    /** 系统安装器也会查这些，但只说「未安装应用」，这里先给出原因。 */
    private fun verify(file: File) {
        val manager = app.packageManager
        @Suppress("DEPRECATION")
        val flags = if (Build.VERSION.SDK_INT >= 28) PackageManager.GET_SIGNING_CERTIFICATES else PackageManager.GET_SIGNATURES
        val next = manager.getPackageArchiveInfo(file.path, flags)
        val mine = manager.getPackageInfo(app.packageName, flags)
        check(next?.packageName == app.packageName) { "下载的文件不是 GG远程 的安装包" }
        check(PackageInfoCompat.getLongVersionCode(next!!) >= PackageInfoCompat.getLongVersionCode(mine)) {
            "安装包的构建号比当前应用旧，系统不允许覆盖安装"
        }
        // 有的系统读不出安装包的签名，留给系统安装器判断
        val signers = next.signers()
        check(signers.isEmpty() || signers == mine.signers()) {
            "安装包和当前应用的签名不同，不能直接覆盖。请到发布页下载，卸载当前应用后再安装，之后需要重新配对"
        }
    }

    @Suppress("DEPRECATION")
    private fun PackageInfo.signers(): Set<String> =
        (if (Build.VERSION.SDK_INT >= 28) signingInfo?.apkContentsSigners else signatures)
            .orEmpty().map { it.toCharsString() }.toSet()

    /** 打开系统安装器。没允许过「安装未知应用」时，系统会带用户去设置。 */
    fun install(activity: Activity) {
        launch = false
        val ready = state as? UpdateState.Ready ?: return
        if (!ready.file.exists()) {
            // 存储空间不够时系统会清掉缓存
            state = UpdateState.Available(ready.release)
            return
        }
        // 有的系统在允许安装未知应用时会结束应用，下次打开接着装
        app.prefs.updatePending = ready.release.version.toString()
        val uri = FileProvider.getUriForFile(activity, "${activity.packageName}.files", ready.file)
        runCatching {
            activity.startActivity(Intent(Intent.ACTION_VIEW)
                .setDataAndType(uri, "application/vnd.android.package-archive")
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
        }.onFailure { state = UpdateState.Broken(ready.release, "打不开系统安装器，请到发布页手动下载") }
    }

    /** 删掉装过的和没下完的。刚写过的可能正在下载，不动。 */
    private fun clean() {
        dir.listFiles().orEmpty().forEach { file ->
            val version = Version.parse(file.name.removePrefix("GGYC-Android-").removeSuffix(".apk"))
            val stale = if (version == null) System.currentTimeMillis() - file.lastModified() > HOUR else version <= current
            if (stale) file.delete()
        }
    }

    /** 当前网络按流量计费。 */
    fun metered() = app.getSystemService(ConnectivityManager::class.java).isActiveNetworkMetered
}

private fun ByteArray.hex() = joinToString("") { "%02x".format(it) }
