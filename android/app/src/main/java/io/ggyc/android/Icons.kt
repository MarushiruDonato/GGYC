package io.ggyc.android

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.ui.Alignment
import androidx.compose.foundation.layout.*
import androidx.compose.material3.Icon
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.PathParser
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp

// 和桌面同样的 24 × 24 线性图标，功能与像素装饰使用不同笔触。
internal enum class Glyph(path: String) {
    Monitor("M4 4H20Q22 4 22 6V16Q22 18 20 18H4Q2 18 2 16V6Q2 4 4 4ZM12 18V21M8 21H16"),
    Phone("M8 2H16Q18 2 18 4V20Q18 22 16 22H8Q6 22 6 20V4Q6 2 8 2ZM11 18.5H13"),
    Pointer("M3 3L21 11L13.5 13.5L11 21Z"),
    Eye("M2 12Q12 -4 22 12Q12 28 2 12ZM15 12A3 3 0 1 1 9 12A3 3 0 1 1 15 12"),
    Activity("M2 12H7L10 3L14 21L17 12H22"),
    Ticket("M3 5H21V9A3 3 0 0 0 21 15V19H3V15A3 3 0 0 0 3 9ZM14 5V8M14 11V13M14 16V19"),
    Share("M8 11L16 6M8 13L16 18M8 12a3 3 0 1 1 -6 0a3 3 0 1 1 6 0M22 5a3 3 0 1 1 -6 0a3 3 0 1 1 6 0M22 19a3 3 0 1 1 -6 0a3 3 0 1 1 6 0"),
    Settings("M10 2H14L15 5L17 6L20 5L22 9L20 11V13L22 15L20 19L17 18L15 19L14 22H10L9 19L7 18L4 19L2 15L4 13V11L2 9L4 5L7 6L9 5ZM15.5 12a3.5 3.5 0 1 1 -7 0a3.5 3.5 0 1 1 7 0"),
    Plus("M12 4V20M4 12H20"),
    Refresh("M20 4V10H14M4 20V14H10M4 9A8.4 8.4 0 0 1 20 10M20 15A8.4 8.4 0 0 1 4 14"),
    Link("M9 7H7A5 5 0 0 0 7 17H9M15 7H17A5 5 0 0 1 17 17H15M8 12H16"),
    Shield("M12 2L21 6V11Q21 18 12 22Q3 18 3 11V6ZM8 12L11 15L16 9"),
    Server("M3 3H21V10H3ZM3 14H21V21H3ZM6 6.5H7M6 17.5H7"),
    Globe("M22 12a10 10 0 1 1 -20 0a10 10 0 1 1 20 0M2 12H22M12 2C6 5 6 19 12 22C18 19 18 5 12 2"),
    Copy("M8 8H21V21H8ZM15 4V3H3V15H4"),
    Paste("M9 4H5V21H19V4H15M9 2H15V6H9ZM9 11H15M9 15H15"),
    Edit("M4 16L17 3L21 7L8 20L3 21ZM14 6L18 10"),
    Pad("M4 4H20Q22 4 22 6V18Q22 20 20 20H4Q2 20 2 18V6Q2 4 4 4ZM2 15H22M12 15V20"),
    Tap("M8 11V4A1.5 1.5 0 0 1 11 4V10V7A1.5 1.5 0 0 1 14 7V10V8A1.5 1.5 0 0 1 17 8V11V10A1.5 1.5 0 0 1 20 10V15C20 23 11 24 7 19L3 13Q2 10 5 11L8 14Z"),
    Keyboard("M2 5H22V19H2ZM5 9h.2M8.5 9h.2M12 9h.2M15.5 9h.2M19 9h.2M5 12h.2M8.5 12h.2M12 12h.2M15.5 12h.2M19 12h.2M8 15H16"),
    Keys("M9 9V6A3 3 0 1 0 6 9H18A3 3 0 1 0 15 6V18A3 3 0 1 0 18 15H6A3 3 0 1 0 9 18Z"),
    Release("M3 4V10H9M3 10A9 9 0 1 1 4 17"),
    Sliders("M3 6H11M15 6H21M3 12H6M10 12H21M3 18H14M18 18H21M15 6a2 2 0 1 1 -4 0a2 2 0 1 1 4 0M10 12a2 2 0 1 1 -4 0a2 2 0 1 1 4 0M18 18a2 2 0 1 1 -4 0a2 2 0 1 1 4 0"),
    Sound("M3 9H7L12 5V19L7 15H3ZM16 9Q19 12 16 15M19 6Q25 12 19 18"),
    Mute("M3 9H7L12 5V19L7 15H3ZM16 9L22 15M22 9L16 15"),
    Rotate("M3 4V10H9M3 10A9 9 0 0 1 21 11M13 14H21V21H13ZM15 14V12A2 2 0 1 1 19 12V14M4 16L8 20"),
    Gauge("M4 19A10 10 0 1 1 20 19M12 14L17 9M4 19H20"),
    Screens("M2 4H15V14H2ZM10 17V20H22V10H18"),
    Scan("M3 8V3H8M16 3H21V8M3 16V21H8M16 21H21V16M7 7H10V10H7ZM14 7H17V10H14ZM7 14H10V17H7ZM14 14H17V17M14 17h.1"),
    Pip("M8 19H2V5H22V9M11 12H22V20H11Z"),
    Open("M14 3H21V10M21 3L11 13M10 5H3V21H19V14"),
    Export("M4 11V21H20V11M12 3V15M7 8L12 3L17 8"),
    Back("M15 5L8 12L15 19"),
    Next("M9 5L16 12L9 19"),
    More("M5 12h.5M12 12h.5M19 12h.5"),
    Close("M6 6L18 18M18 6L6 18"),
    Check("M4 12L9 17L20 6"),
    Alert("M22 12a10 10 0 1 1 -20 0a10 10 0 1 1 20 0M12 7V13M12 17h.1"),
    Down("M5 9L12 16L19 9"),
    Up("M5 15L12 8L19 15"),
    ArrowLeft("M20 12H4M11 5L4 12L11 19"),
    ArrowUp("M12 20V4M5 11L12 4L19 11"),
    Folder("M3 5H9L11.5 8H21V19H3Z"),
    FolderPlus("M3 5H9L11.5 8H21V19H3ZM12 10.5V16.5M9 13.5H15"),
    Search("M17 10.5a6.5 6.5 0 1 1 -13 0a6.5 6.5 0 1 1 13 0M15.5 15.5L20.5 20.5"),
    Star("M12 3L14.8 8.8L21 9.7L16.5 14.1L17.6 20.4L12 17.4L6.4 20.4L7.5 14.1L3 9.7L9.2 8.8Z"),
    Pause("M8 5V19M16 5V19"),
    Trash("M4 6H20M9 6V3H15V6M6 6L7 21H17L18 6M10 10V17M14 10V17"),
    Image("M3 4H21V20H3ZM3 17L9 11L14 16L17 13L21 17M17 8.5a1.5 1.5 0 1 1 -3 0a1.5 1.5 0 1 1 3 0"),
    Film("M3 5H21V19H3ZM10 9L15 12L10 15Z"),
    Music("M9 18V5L20 3V16M9 18a3 3 0 1 1 -6 0a3 3 0 1 1 6 0M20 16a3 3 0 1 1 -6 0a3 3 0 1 1 6 0"),
    Page("M5 2H14L19 7V22H5ZM14 2V7H19"),
    PageText("M5 2H14L19 7V22H5ZM14 2V7H19M9 12H15M9 16H15"),
    Archive("M5 2H14L19 7V22H5ZM14 2V7H19M10 10h.1M10 13h.1M10 16V18"),
    Program("M4 4H20V20H4ZM9 9L15 15M15 9L9 15");

    /** 实心版，用于已收藏的星标。 */
    val filled by lazy {
        ImageVector.Builder(name, 24.dp, 24.dp, 24f, 24f)
            .apply { addPath(PathParser().parsePathString(path).toNodes(), fill = SolidColor(Color.Black)) }.build()
    }

    val vector by lazy {
        ImageVector.Builder(name, 24.dp, 24.dp, 24f, 24f).apply {
            addPath(
                pathData = PathParser().parsePathString(path).toNodes(),
                stroke = SolidColor(Color.Black), strokeLineWidth = 1.75f,
                strokeLineCap = StrokeCap.Round, strokeLineJoin = StrokeJoin.Round,
            )
        }.build()
    }
}

@Composable
internal fun Symbol(icon: Glyph, color: Color = palette.sub, size: Dp = 20.dp, label: String? = null) {
    Icon(icon.vector, label, Modifier.size(size), tint = color)
}

internal val Cyan = Color(0xFF22D3EE)
internal val Violet = Color(0xFF8B5CF6)

@Composable
internal fun PixelLogo(size: Dp = 26.dp, alpha: Float = 1f) {
    Canvas(Modifier.size(size)) {
        val cell = this.size.width / 13
        listOf("01111", "10001", "10001", "10001", "01111", "00001", "00011", "11110")
            .forEachIndexed { y, row ->
                row.forEachIndexed { x, bit ->
                    if (bit == '1') {
                        drawRect(Cyan.copy(alpha), Offset((x + 1) * cell, (y + 2) * cell), Size(cell, cell))
                        drawRect(Violet.copy(alpha), Offset((x + 7) * cell, (y + 3) * cell), Size(cell, cell))
                    }
                }
            }
    }
}

@Composable
internal fun Dot(color: Color, size: Dp = 6.dp) {
    Canvas(Modifier.size(size)) { drawRect(color) }
}

@Composable
internal fun Accent() {
    Row(horizontalArrangement = Arrangement.spacedBy(2.dp)) {
        listOf(14 to Cyan, 5 to Cyan.copy(.6f), 3 to Violet.copy(.5f), 10 to Violet, 3 to Violet.copy(.25f))
            .forEach { (width, color) -> Canvas(Modifier.size(width.dp, 3.dp)) { drawRect(color) } }
    }
}

@Composable
internal fun Indicator(vertical: Boolean = false) {
    Canvas(if (vertical) Modifier.size(3.dp, 18.dp) else Modifier.size(18.dp, 3.dp)) {
        val block = if (vertical) Size(size.width, 8.5.dp.toPx()) else Size(8.5.dp.toPx(), size.height)
        drawRect(Cyan, size = block)
        drawRect(Violet, topLeft = Offset(size.width - block.width, size.height - block.height), size = block)
    }
}

@Composable
internal fun Corner(modifier: Modifier = Modifier) {
    Canvas(modifier.size(10.dp)) {
        val u = size.width / 10
        val s = Size(4 * u, 4 * u)
        drawRect(Cyan.copy(.6f), size = s)
        drawRect(Violet.copy(.56f), Offset(6 * u, 0f), s)
        drawRect(Violet.copy(.33f), Offset(6 * u, 6 * u), s)
    }
}

@Composable
internal fun BridgePixels() {
    Canvas(Modifier.size(34.dp, 7.dp)) {
        val u = size.width / 34
        repeat(5) { i ->
            val side = if (i == 0 || i == 4) 7 * u else 3 * u
            val left = (size.width - 7 * u) * i / 4 + (7 * u - side) / 2
            drawRect(androidx.compose.ui.graphics.lerp(Cyan, Violet, i / 4f), Offset(left, (size.height - side) / 2), Size(side, side))
        }
    }
}

@Composable
internal fun MonitorBadge(online: Boolean, phone: Boolean = false) {
    Box(Modifier.size(38.dp).background(palette.selected, ButtonShape), contentAlignment = Alignment.Center) {
        val ink = if (online) palette.ink else palette.muted
        Canvas(Modifier.size(19.dp)) {
            val px = size.width / 16
            fun line(x: Int, y: Int, w: Int, h: Int) {
                drawRect(ink, Offset(x * px, y * px), Size(w * px, h * px))
            }
            if (phone) {
                line(4, 0, 8, 1)
                line(4, 15, 8, 1)
                line(3, 1, 1, 14)
                line(12, 1, 1, 14)
                line(7, 12, 2, 1)
                return@Canvas
            }
            line(1, 1, 14, 1)
            line(1, 11, 14, 1)
            line(0, 2, 1, 9)
            line(15, 2, 1, 9)
            line(7, 12, 2, 2)
            line(4, 14, 8, 1)
        }
    }
}

@Composable
internal fun Signal(rtt: Double?) {
    val bars = when {
        rtt == null -> 0
        rtt < 20 -> 4
        rtt < 50 -> 3
        rtt < 120 -> 2
        else -> 1
    }
    val tint = when (bars) { 4 -> Cyan; 3 -> palette.green; else -> palette.amber }
    val track = palette.track
    Canvas(Modifier.size(18.dp, 14.dp)) {
        repeat(4) { i ->
            val h = size.height * (i + 1) / 4
            drawRect(if (i < bars) tint else track, Offset(size.width * i / 4, size.height - h), Size(size.width / 6, h))
        }
    }
}
