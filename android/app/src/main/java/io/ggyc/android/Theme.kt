package io.ggyc.android

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

@Immutable
internal class Palette(val dark: Boolean) {
    val canvas = if (dark) Color(0xFF0F1117) else Color.White
    val glass = if (dark) Color(0xDB161923) else Color(0xE0F4F7FC)
    val block = if (dark) Color(0xFF1A1E29) else Color(0xFFF4F6F9)
    val track = if (dark) Color(0xFF242938) else Color(0xFFECEFF4)
    val selected = if (dark) Color(0xFF393E50) else Color.White
    val line = if (dark) Color.White.copy(.09f) else Color(0xFF0F172A).copy(.07f)
    val ink = if (dark) Color(0xFFF4F4F5) else Color(0xFF18181B)
    val sub = if (dark) Color(0xFFA1A1AA) else Color(0xFF52525B)
    val muted = if (dark) Color(0xFF9595A0) else Color(0xFF71717A)
    val blue = if (dark) Color(0xFF3B82F6) else Color(0xFF2563EB)
    val green = if (dark) Color(0xFF34D399) else Color(0xFF10B981)
    val amber = if (dark) Color(0xFFFBBF24) else Color(0xFFF59E0B)
    val rose = if (dark) Color(0xFFFB7185) else Color(0xFFE11D48)
    val violet = if (dark) Color(0xFFA78BFA) else Color(0xFF7C3AED)
    val successText = if (dark) green else Color(0xFF047857)
    val warnText = if (dark) amber else Color(0xFFB45309)
}

private val LocalPalette = staticCompositionLocalOf { Palette(false) }
internal val palette: Palette @Composable get() = LocalPalette.current
internal val CardShape = RoundedCornerShape(14.dp)
internal val ButtonShape = RoundedCornerShape(10.dp)

@Composable
internal fun GgycTheme(dark: Boolean = isSystemInDarkTheme(), content: @Composable () -> Unit) {
    val p = remember(dark) { Palette(dark) }
    val colors = (if (dark) darkColorScheme() else lightColorScheme()).copy(
        primary = p.blue, onPrimary = Color.White, background = p.canvas, surface = p.canvas,
        onSurface = p.ink, onBackground = p.ink, surfaceVariant = p.block, onSurfaceVariant = p.sub,
        outlineVariant = p.line, error = p.rose, secondary = p.blue,
    )
    CompositionLocalProvider(LocalPalette provides p) {
        MaterialTheme(colorScheme = colors) {
            ProvideTextStyle(TextStyle(color = p.ink, fontSize = 14.sp, lineHeight = 20.sp), content)
        }
    }
}

@Composable
internal fun Label(
    text: String, size: Int = 14, color: Color = palette.ink, bold: Boolean = false,
    mono: Boolean = false, modifier: Modifier = Modifier, lines: Int = 1,
) {
    Text(
        text, modifier, color, fontSize = size.sp, lineHeight = (size + 6).sp,
        fontWeight = if (bold) FontWeight.SemiBold else FontWeight.Normal,
        fontFamily = if (mono) FontFamily.Monospace else null,
        maxLines = lines, overflow = TextOverflow.Ellipsis,
        style = TextStyle(fontFeatureSettings = if (mono) "tnum" else null),
    )
}

@Composable
internal fun Tool(
    icon: Glyph, description: String, modifier: Modifier = Modifier, background: Color = palette.block,
    tint: Color = palette.sub, compact: Boolean = false, enabled: Boolean = true, onClick: () -> Unit,
) {
    Box(
        modifier.size(if (compact) 40.dp else 48.dp).clip(ButtonShape)
            .clickable(enabled = enabled, role = Role.Button, onClick = onClick), contentAlignment = Alignment.Center,
    ) {
        Box(Modifier.size(36.dp).background(background, ButtonShape), contentAlignment = Alignment.Center) {
            Symbol(icon, if (enabled) tint else tint.copy(.35f), 18.dp, description)
        }
    }
}

@Composable
internal fun Action(
    text: String, modifier: Modifier = Modifier, icon: Glyph? = null, primary: Boolean = false,
    color: Color = if (primary) Color.White else palette.ink,
    background: Color = if (primary) palette.blue else palette.block,
    enabled: Boolean = true, compact: Boolean = false, onLongClick: (() -> Unit)? = null, onClick: () -> Unit,
) {
    Row(
        modifier.heightIn(min = if (compact) 40.dp else 48.dp).clip(ButtonShape)
            .background(if (enabled) background else palette.track)
            .combinedClickable(enabled = enabled, role = Role.Button, onLongClick = onLongClick, onClick = onClick)
            .padding(horizontal = if (compact) 9.dp else 12.dp, vertical = 6.dp),
        horizontalArrangement = Arrangement.spacedBy(5.dp, Alignment.CenterHorizontally),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        val ink = if (enabled) color else palette.muted
        if (icon != null) Symbol(icon, ink, 16.dp)
        Label(text, if (compact) 12 else 13, ink, bold = true)
    }
}

@Composable
internal fun <T> Segments(
    values: List<T>, selected: T, modifier: Modifier = Modifier, title: (T) -> String = { it.toString() },
    dot: ((T) -> Color)? = null, select: (T) -> Unit,
) {
    Row(modifier.fillMaxWidth().selectableGroup().background(palette.track, ButtonShape).padding(3.dp)) {
        values.forEach { value ->
            val active = value == selected
            Box(
                Modifier.weight(1f).heightIn(min = 38.dp).clip(RoundedCornerShape(8.dp))
                    .background(if (active) palette.selected else Color.Transparent)
                    .selectable(active, role = Role.RadioButton) { select(value) }
                    .padding(vertical = 6.dp, horizontal = 2.dp),
                contentAlignment = Alignment.Center,
            ) {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(7.dp)) {
                    dot?.let { Dot(it(value)) }
                    Label(title(value), 12, if (active) palette.ink else palette.sub, active)
                }
            }
        }
    }
}

@Composable
internal fun Block(
    modifier: Modifier = Modifier, color: Color = palette.block, gap: Dp = 10.dp,
    padding: Dp = 14.dp, content: @Composable ColumnScope.() -> Unit,
) {
    Column(
        modifier.fillMaxWidth().background(color, CardShape).padding(padding),
        verticalArrangement = Arrangement.spacedBy(gap), content = content,
    )
}

@Composable
internal fun Heading(text: String, trailing: @Composable RowScope.() -> Unit = {}) {
    Row(Modifier.fillMaxWidth().heightIn(min = 52.dp), verticalAlignment = Alignment.CenterVertically) {
        Label(text, 21, bold = true, modifier = Modifier.weight(1f))
        trailing()
    }
}

@Composable
internal fun Toggle(text: String, value: Boolean, onChange: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth().heightIn(min = 48.dp)
            .toggleable(value, role = Role.Switch, onValueChange = onChange),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Label(text, 14, modifier = Modifier.weight(1f), lines = 2)
        Switch(value, onCheckedChange = null)
    }
}

@Composable
internal fun Note(text: String, color: Color = palette.sub) {
    Row(
        Modifier.fillMaxWidth().background(color.copy(.08f), ButtonShape).padding(12.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Box(Modifier.padding(top = 6.dp)) { Dot(color) }
        Label(text, 13, color, lines = 8)
    }
}

@Composable
internal fun Tag(text: String, color: Color) {
    Row(
        Modifier.background(color.copy(.09f), RoundedCornerShape(7.dp)).padding(horizontal = 7.dp, vertical = 3.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(5.dp),
    ) {
        Dot(color, 5.dp)
        Label(text, 11, color, bold = true)
    }
}

@Composable
internal fun EmptyHint(icon: Glyph, title: String, text: String, action: @Composable () -> Unit = {}) {
    Column(
        Modifier.fillMaxWidth().padding(vertical = 36.dp, horizontal = 10.dp),
        horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Box(Modifier.size(64.dp).background(palette.block, CardShape), contentAlignment = Alignment.Center) {
            Symbol(icon, palette.sub, 29.dp)
            Corner(Modifier.align(Alignment.TopEnd).padding(6.dp))
        }
        Label(title, 16, bold = true)
        Label(text, 13, palette.muted, lines = 3)
        action()
    }
}
