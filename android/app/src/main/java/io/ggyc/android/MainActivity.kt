package io.ggyc.android

import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.blur
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive

internal const val SHOW_DEVICES = "io.ggyc.android.DEVICES"
internal const val SHOW_DOCTOR = "io.ggyc.android.DIAGNOSE"
internal val LocalConnect = staticCompositionLocalOf<(Target, Boolean) -> Unit> { { _, _ -> } }
internal val LocalReturn = staticCompositionLocalOf<() -> Unit> { {} }

class MainActivity : ComponentActivity() {
    private val model by viewModels<MainModel>()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        if (savedInstanceState == null && intent.action == SHOW_DOCTOR) model.tab = Tab.Diagnostics
        setContent {
            GgycTheme {
                CompositionLocalProvider(LocalConnect provides ::connect, LocalReturn provides ::returnToSession) {
                    Home(model)
                }
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        if (intent.action == SHOW_DEVICES) {
            model.tab = Tab.Devices
            model.selected = null
            model.temp = false
        } else if (intent.action == SHOW_DOCTOR) {
            model.tab = Tab.Diagnostics
            model.selected = null
            model.diagnose(true)
        }
    }

    override fun onStart() {
        super.onStart()
        model.resumePairing()
    }

    override fun onStop() {
        if (!isChangingConfigurations) model.backgroundPairing()
        super.onStop()
    }

    private fun returnToSession() {
        // 手填地址或临时码后直接连接时，避免输入法随横屏保留并吞掉第一次侧滑。
        WindowCompat.getInsetsController(window, window.decorView).hide(WindowInsetsCompat.Type.ime())
        startActivity(Intent(this, SessionActivity::class.java))
    }

    private fun connect(target: Target, watch: Boolean) {
        val session = model.ggyc.session
        if (session.state?.terminal == true) session.disconnect()
        when {
            model.probe?.running == true -> toast("请先结束测速")
            model.selfId.isBlank() -> toast("正在加载本机身份")
            session.state != null -> {
                if (session.state?.target == target || (target.device != null && target.device == session.state?.target?.device)) returnToSession()
                else toast("请先在会话卡片上点「断开连接」")
            }
            else -> {
                val paired = target.device?.takeIf { id -> model.devices.any { it.id == id } }
                session.start(target, model.preset(paired), model.settings, watch, paired)
                returnToSession()
            }
        }
    }
}

@Composable
private fun Home(vm: MainModel) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val generation = vm.ggyc.networkGeneration
    LaunchedEffect(lifecycle, vm.tab, vm.temp, vm.selfId, generation, vm.activeDevice) {
        if (vm.selfId.isBlank()) return@LaunchedEffect
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            when (vm.tab) {
                Tab.Devices -> try {
                    vm.refresh()
                    while (isActive) {
                        delay(5_000)
                        vm.checkPresence()
                    }
                } finally {
                    vm.pausePresence()
                }
                Tab.Connect -> if (!vm.temp) {
                    while (isActive) {
                        val start = android.os.SystemClock.elapsedRealtime()
                        vm.discover()
                        delay((5000 - (android.os.SystemClock.elapsedRealtime() - start)).coerceAtLeast(100))
                    }
                }
                Tab.Diagnostics -> vm.diagnose()
                Tab.Settings -> Unit
            }
        }
    }
    LaunchedEffect(lifecycle, vm.settings.updates) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) { vm.ggyc.updates.watch(vm.settings.updates) }
    }
    val selected = vm.devices.find { it.id == vm.selected }
    val showDetail = vm.tab == Tab.Devices && selected != null
    BackHandler(enabled = showDetail || vm.tab != Tab.Devices) {
        if (showDetail) vm.selected = null else vm.tab = Tab.Devices
    }
    val blur = if (vm.pair != null) Modifier.blur(6.dp) else Modifier
    BoxWithConstraints(Modifier.fillMaxSize().background(palette.canvas).then(blur)) {
        val wide = maxWidth >= 600.dp
        Row(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Horizontal))) {
            if (wide) Navigation(vm, true)
            Column(Modifier.weight(1f).fillMaxHeight()) {
                Box(Modifier.weight(1f).fillMaxWidth().statusBarsPadding()) {
                    when {
                        vm.initError.isNotEmpty() -> EmptyHint(Glyph.Alert, "本机身份加载失败", vm.initError) {
                            Action("重试", primary = true, onClick = vm::initialize)
                        }
                        vm.selfId.isEmpty() -> CircularProgressIndicator(Modifier.align(Alignment.Center))
                        vm.tab == Tab.Devices -> Row(Modifier.fillMaxSize()) {
                            if (wide || !showDetail) {
                                Box(if (wide) Modifier.fillMaxHeight().weight(.88f).navigationBarsPadding() else Modifier.fillMaxSize()) {
                                    DeviceList(vm)
                                }
                            }
                            if (wide) VerticalDivider(color = palette.line)
                            if (wide || showDetail) {
                                Box(Modifier.weight(1.15f).fillMaxHeight().navigationBarsPadding()) {
                                    if (selected != null) DeviceDetail(vm, selected, wide)
                                    else Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                                        EmptyHint(Glyph.Monitor, "设备详情", "在左侧选择已配对的电脑，查看线路和预设。")
                                    }
                                }
                            }
                        }
                        else -> Box(
                            Modifier.align(Alignment.TopCenter).widthIn(max = 680.dp).fillMaxSize()
                                .then(if (wide) Modifier.navigationBarsPadding() else Modifier)
                        ) {
                            when (vm.tab) {
                                Tab.Connect -> Connections(vm)
                                Tab.Diagnostics -> Diagnostics(vm)
                                Tab.Settings -> SettingsPage(vm)
                                else -> Unit
                            }
                        }
                    }
                }
                if (!wide && !showDetail) Navigation(vm, false)
            }
        }
    }
    vm.pair?.let { PairSheet(vm, it) }
    vm.rename?.let { RenameDialog(vm, it) }
    vm.unpair?.let { d ->
        AlertDialog(
            onDismissRequest = { vm.unpair = null },
            title = { Text("取消配对？") },
            text = { Text("移除「${d.name}」的信任和连接预设。之后需重新配对才能直接连接。") },
            confirmButton = { TextButton(onClick = { vm.unpair = null; vm.forget(d) }) { Label("取消配对", color = palette.rose) } },
            dismissButton = { TextButton(onClick = { vm.unpair = null }) { Text("保留") } },
        )
    }
    vm.probe?.let { NetworkTest(vm, it) }
    // 别的弹窗开着时先不打扰
    if (vm.ggyc.updates.showing && vm.pair == null && vm.probe == null && vm.rename == null && vm.unpair == null) UpdateDialog(vm.ggyc.updates, interrupts = when {
        vm.ggyc.session.state?.terminal == false -> "正在进行的远程会话"
        vm.ggyc.files.busy -> "正在传输的文件"
        else -> null
    })
}

@Composable
private fun Navigation(vm: MainModel, rail: Boolean) {
    val items: @Composable () -> Unit = {
        Tab.entries.forEach { item ->
            val active = vm.tab == item
            val ink = if (active) palette.ink else palette.muted
            Box(
                (if (rail) Modifier.fillMaxWidth().height(74.dp) else Modifier.width(76.dp).height(62.dp))
                    .selectable(active, role = Role.Tab) { vm.tab = item; vm.selected = null },
                contentAlignment = Alignment.Center,
            ) {
                if (active) Box(Modifier.align(if (rail) Alignment.CenterStart else Alignment.TopCenter)) {
                    Indicator(rail)
                }
                Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(3.dp)) {
                    Symbol(item.icon, ink, 21.dp)
                    Label(item.title, 11, ink, active)
                }
            }
        }
    }
    if (rail) {
        Column(
            Modifier.width(80.dp).fillMaxHeight().background(palette.glass).systemBarsPadding()
                .verticalScroll(rememberScrollState()).selectableGroup(), horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Spacer(Modifier.height(18.dp))
            PixelLogo(34.dp)
            Spacer(Modifier.height(16.dp))
            items()
        }
    } else {
        HorizontalDivider(color = palette.line)
        Row(
            Modifier.fillMaxWidth().background(palette.glass).navigationBarsPadding().selectableGroup(),
            horizontalArrangement = Arrangement.SpaceEvenly,
        ) { items() }
    }
}

@Composable
internal fun ActiveSession(vm: MainModel) {
    val session = vm.ggyc.session
    val state = session.state ?: return
    val generation = session.serviceGeneration
    SessionCard(state, session.inBackground, LocalReturn.current) {
        if (generation == session.serviceGeneration) session.disconnect()
    }
}

@Composable
internal fun SessionCard(s: SessionState, background: Boolean, resume: () -> Unit, disconnect: () -> Unit) {
    val status = if (background) "后台会话" else s.phase.title
    val info = s.hud?.let { data ->
        // rx 为最近一秒的视频分片与纠错数据，和音频、协议总流量分开标注。
        val rx = data.number("rx")
        val detail = if (background && rx != null) "视频接收 ${rx.metric(" Mbps", 2)}" else data.text("label")
        listOf(s.route, detail, data.optLong("time").durationText())
            .filter { it.isNotBlank() }.joinToString(" · ")
    } ?: s.message
    Block(color = palette.blue.copy(.07f), padding = 12.dp, gap = 10.dp) {
        Row(
            Modifier.fillMaxWidth().clip(ButtonShape).clickable(onClick = resume).heightIn(min = 48.dp),
            verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(9.dp),
        ) {
            Indicator(true)
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    Label(s.target.name, 15, bold = true, modifier = Modifier.weight(1f))
                    Tag(status, if (s.terminal) palette.rose else palette.blue)
                }
                Label(info, 12, palette.sub, lines = 2)
            }
        }
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
            Action(
                if (s.terminal) "关闭" else "断开连接", Modifier.weight(1f),
                color = if (palette.dark) palette.rose else Color(0xFFBE123C),
                background = palette.rose.copy(.1f), onClick = disconnect,
            )
            Action(if (s.terminal) "查看详情" else "返回会话", Modifier.weight(1.3f), primary = true, onClick = resume)
        }
    }
}
