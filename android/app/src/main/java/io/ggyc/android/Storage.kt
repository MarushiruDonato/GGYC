package io.ggyc.android

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.storage.StorageManager
import android.provider.OpenableColumns
import android.provider.Settings
import android.webkit.MimeTypeMap
import androidx.core.app.ShareCompat
import androidx.core.content.FileProvider
import androidx.core.net.toUri
import org.json.JSONObject
import java.io.File
import java.util.Locale

/**
 * 手机存储的访问。没有“所有文件”权限时，新系统仍允许往下载目录存文件，只是看不到别的应用的文件，
 * 发送照片和文档走系统选择器，所以权限只在用户想浏览整个存储时才申请。
 */
internal object Storage {
    /** Android 11 起是单独的设置页，之前是普通的运行时权限。 */
    val settingsPage get() = Build.VERSION.SDK_INT >= 30

    fun canBrowse(context: Context) =
        if (Build.VERSION.SDK_INT >= 30) Environment.isExternalStorageManager()
        else context.checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE) == PackageManager.PERMISSION_GRANTED

    /** 旧系统没有权限时连下载目录也写不了。 */
    fun canSave(context: Context) = settingsPage || canBrowse(context)

    fun accessSettings(context: Context): List<Intent> = if (Build.VERSION.SDK_INT < 30) emptyList() else listOf(
        Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, Uri.fromParts("package", context.packageName, null)),
        Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION),
    )

    fun deviceLabel(context: Context) =
        if (context.resources.configuration.smallestScreenWidthDp >= 600) "平板存储" else "手机存储"

    @Suppress("DEPRECATION") // 直接按路径读写，原生层不经过 ContentResolver
    private val shared: File get() = Environment.getExternalStorageDirectory()

    val downloads: String get() = File(shared, Environment.DIRECTORY_DOWNLOADS).path

    fun roots(context: Context): List<Place> {
        val main = Place(deviceLabel(context), shared.path)
        if (Build.VERSION.SDK_INT < 30) return listOf(main)
        val cards = context.getSystemService(StorageManager::class.java).storageVolumes
            .filter { !it.isPrimary && it.state == Environment.MEDIA_MOUNTED }
            .mapNotNull { volume -> volume.directory?.let { Place(volume.getDescription(context), it.path) } }
        return listOf(main) + cards
    }

    fun places(context: Context): List<Place> {
        val folders = listOf(
            "下载" to Environment.DIRECTORY_DOWNLOADS, "相机" to Environment.DIRECTORY_DCIM,
            "图片" to Environment.DIRECTORY_PICTURES, "视频" to Environment.DIRECTORY_MOVIES,
            "文档" to Environment.DIRECTORY_DOCUMENTS, "音乐" to Environment.DIRECTORY_MUSIC,
        )
        return folders.map { (label, name) -> Place(label, File(shared, name).path) }.filter { File(it.path).isDirectory } + roots(context)
    }

    /** 选择器给的地址换成一个上传来源。授权存下来，暂停后重新打开应用仍能继续传。 */
    fun picked(context: Context, uri: Uri): JSONObject {
        val resolver = context.contentResolver
        runCatching { resolver.takePersistableUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION) }
        var name: String? = null
        var size = 0L
        runCatching {
            resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE), null, null, null)?.use {
                if (it.moveToFirst()) {
                    name = it.getString(0)
                    if (!it.isNull(1)) size = it.getLong(1)
                }
            }
        }
        return obj("path" to uri.toString(), "name" to portableName(name ?: uri.lastPathSegment), "size" to size)
    }

    fun release(context: Context, uri: String) {
        runCatching {
            context.contentResolver.releasePersistableUriPermission(uri.toUri(), Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
    }

    /** 让相册和文件应用马上看到收到的内容。 */
    fun announce(context: Context, path: String) = scan(context, contents(path))

    fun contents(path: String) = File(path).walk().filter { it.isFile }.take(2_000).map { it.path }.toList()

    /** 重新登记这些文件，已经不在的会从媒体库里去掉。 */
    fun scan(context: Context, files: List<String>) {
        if (files.isNotEmpty()) MediaScannerConnection.scanFile(context, files.toTypedArray(), null, null)
    }

    /** 别的应用按类型决定能不能打开。系统认不出的按大类给，仍不知道就是任意类型。 */
    fun mime(name: String): String {
        val extension = name.substringAfterLast('.', "").lowercase(Locale.ROOT)
        return MimeTypeMap.getSingleton().getMimeTypeFromExtension(extension) ?: when (fileKind(name)) {
            FileKind.Image -> "image/*"
            FileKind.Video -> "video/*"
            FileKind.Audio -> "audio/*"
            FileKind.Text -> "text/plain"
            else -> "*/*"
        }
    }

    private fun shareable(context: Context, file: File) = FileProvider.getUriForFile(context, "${context.packageName}.files", file)

    /**
     * 用默认应用打开。允许写回，在文档应用里改完能直接保存。
     * 对方在自己的任务里运行，不压在文件页上面，否则点传输通知会叠出第二个文件页。
     * 每次都开新的一份，否则会切回上次的页面，看到的是旧内容，保存时还会盖掉新文件。系统的分享面板也这样做。
     */
    fun viewIntent(context: Context, file: File, type: String = mime(file.name)): Intent = Intent(Intent.ACTION_VIEW)
        .setDataAndType(shareable(context, file), type)
        .addFlags(Intent.FLAG_ACTIVITY_NEW_DOCUMENT or Intent.FLAG_ACTIVITY_MULTIPLE_TASK)
        .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)

    /** 系统的分享面板。几种文件一起分享时，类型取它们共同的部分。 */
    fun shareIntent(context: Context, files: List<File>): Intent {
        val types = files.map { mime(it.name) }.distinct()
        val type = types.singleOrNull() ?: types.map { it.substringBefore('/') }.distinct().singleOrNull()?.let { "$it/*" } ?: "*/*"
        return ShareCompat.IntentBuilder(context).setType(type)
            .apply { files.forEach { addStream(shareable(context, it)) } }.createChooserIntent()
    }

    fun names(dir: String) = File(dir).list().orEmpty().toSet()

    /** 系统和其他应用要用的文件夹，不能改名或删除。 */
    fun reserved(context: Context) = places(context).map { it.path }.toSet() + File(shared, "Android").path

    /** 原生层读选择器给的文件时调用，在后台线程上。返回归调用方所有的描述符，-1 是找不到，-2 是没有授权。 */
    fun open(context: Context, uri: String): Int = try {
        context.contentResolver.openFileDescriptor(uri.toUri(), "r")?.detachFd() ?: -1
    } catch (_: SecurityException) {
        -2
    } catch (_: Exception) {
        -1
    }
}
