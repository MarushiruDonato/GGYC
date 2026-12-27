package io.ggyc.android

import android.content.Context
import android.content.Intent
import androidx.activity.compose.LocalActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.core.net.toUri
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.withResumed

internal fun Context.browse(url: String) {
    runCatching { startActivity(Intent(Intent.ACTION_VIEW, url.toUri())) }.onFailure { toast("请安装浏览器后重试") }
}

/** 安装会结束应用，[interrupts] 是正在进行、会被打断的事。 */
@Composable
internal fun UpdateDialog(updates: Updates, interrupts: String?) {
    val state = updates.state as? UpdateState.Found ?: return
    val release = state.release
    val context = LocalContext.current
    val activity = LocalActivity.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val size = if (release.size > 0) release.size.sizeText() else ""
    val notifications = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {}
    if (updates.launch) LaunchedEffect(Unit) {
        lifecycle.withResumed { activity?.let(updates::install) }
    }
    AlertDialog(
        onDismissRequest = updates::hide,
        title = {
            Text(when (state) {
                is UpdateState.Available -> "发现新版本 ${release.version}"
                is UpdateState.Downloading -> "正在下载 ${release.version}"
                is UpdateState.Ready -> "可以安装 ${release.version}"
                is UpdateState.Broken -> "更新失败"
            })
        },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                when (state) {
                    is UpdateState.Available -> {
                        Label("当前版本 ${BuildConfig.VERSION_NAME}" + if (size.isEmpty()) "" else " · 安装包 $size", 13, palette.sub)
                        Label("下载核对后由系统安装，设置和配对记录都会保留。", 14, lines = 4)
                        if (updates.metered()) Note("当前网络可能按流量计费。", palette.warnText)
                    }
                    is UpdateState.Downloading -> {
                        val fraction = updates.fraction
                        if (fraction != null) LinearProgressIndicator({ fraction }, Modifier.fillMaxWidth())
                        else LinearProgressIndicator(Modifier.fillMaxWidth())
                        Label(updates.done.sizeText() + if (size.isEmpty()) "" else " / $size", 13, palette.sub, mono = true)
                    }
                    is UpdateState.Ready -> Label("安装包已核对。安装时应用会关闭，装完请重新打开。", 14, lines = 4)
                    is UpdateState.Broken -> Label(state.reason, 14, lines = 8)
                }
                if (interrupts != null && state !is UpdateState.Broken) Note("安装会中断$interrupts。", palette.warnText)
                if (state is UpdateState.Available) TextButton({ context.browse(release.page) }, contentPadding = PaddingValues(0.dp)) {
                    Label("查看更新说明", 13, palette.blue)
                }
            }
        },
        confirmButton = {
            when (state) {
                is UpdateState.Available -> TextButton({
                    updates.download()
                    // 后台下载的进度和结果显示在通知里
                    activity?.askNotifications(notifications)
                }) { Label("立即更新", color = palette.blue, bold = true) }
                is UpdateState.Downloading -> TextButton(updates::hide) { Text("后台下载") }
                is UpdateState.Ready -> TextButton({ activity?.let(updates::install) }) { Label("安装", color = palette.blue, bold = true) }
                is UpdateState.Broken -> TextButton(updates::download) { Text("重试") }
            }
        },
        dismissButton = {
            when (state) {
                is UpdateState.Available -> Row {
                    TextButton(updates::skip) { Label("跳过此版本", color = palette.sub) }
                    TextButton(updates::hide) { Text("稍后") }
                }
                is UpdateState.Downloading -> TextButton(updates::cancel) { Label("取消", color = palette.sub) }
                is UpdateState.Ready -> TextButton(updates::hide) { Text("稍后") }
                is UpdateState.Broken -> Row {
                    TextButton(updates::hide) { Label("关闭", color = palette.sub) }
                    TextButton({ context.browse(release.page) }) { Text("打开发布页") }
                }
            }
        },
    )
}

/** 设置页里的更新一栏。 */
@Composable
internal fun UpdateSettings(updates: Updates, every: UpdateEvery, change: (UpdateEvery) -> Unit) {
    val state = updates.state
    val current = "v${BuildConfig.VERSION_NAME} (${BuildConfig.VERSION_CODE})"
    when (state) {
        is UpdateState.Found -> SettingLink(Glyph.Refresh, when (state) {
            is UpdateState.Available -> "更新到 ${state.release.version}"
            is UpdateState.Downloading -> "正在下载 ${state.release.version}"
            is UpdateState.Ready -> "安装 ${state.release.version}"
            is UpdateState.Broken -> "更新失败，点此查看"
        }, current, onclick = updates::show)
        else -> SettingLink(Glyph.Refresh, if (state == UpdateState.Checking) "正在检查…" else "检查更新", current) {
            updates.check(manual = true)
        }
    }
    val result = when (state) {
        UpdateState.Latest -> "已是最新版本"
        UpdateState.Unpublished -> "暂未发布 Android 安装包"
        is UpdateState.Failed -> "检查失败。${state.reason}"
        else -> null
    }
    if (result != null) Label(result, 12, palette.sub, lines = 3)
    if (state is UpdateState.Failed || state == UpdateState.Unpublished) {
        val context = LocalContext.current
        Action("查看发布页", background = palette.selected, compact = true) { context.browse("$REPO/releases") }
    }
    Label("自动检查更新", 12, palette.sub)
    Segments(UpdateEvery.entries, every, title = { it.title }, select = change)
    Label("只在打开应用时检查，发现新版本会先询问，不会自动下载。", 12, palette.muted, lines = 3)
}
