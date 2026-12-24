package app.archdesk.ui

import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

/**
 * ArchDesk design tokens, ported from `apps/archdesk/src/ui/theme.rs`
 * (dark palette, accent Blue). 4 px grid: every size is a multiple of 4.
 */
object Palette {
    val window = Color(0xFF0D1117)
    val canvas = Color(0xFF0B0E18)
    val surface = Color(0xFF161B2C)
    val sunken = Color(0xFF0F1420)
    val input = Color(0xFF161B2C)
    val inputInset = Color(0xFF0D1117)
    val control = Color(0xFF1E2540)
    val controlHover = Color(0xFF283052)
    val border = Color(0xFF1E2540)
    val divider = Color(0xFF1A1E2E)
    val text = Color(0xFFE8EAED)
    val text2 = Color(0xFFC2C6D8)
    val text3 = Color(0xFFA0A6C0)
    val text4 = Color(0xFF8B90A0)
    val text5 = Color(0xFF6B7094)
    val disabled = Color(0xFF4A4F66)
    val accent = Color(0xFF4F78FF)
    val accentEnd = Color(0xFF5B4FFF)
    val onAccent = Color.White

    /** `accent_soft` / `accent_soft_border`: accent mixed 82 % / 65 % towards #0D1117. */
    val accentSoft = Color(0xFF192441)
    val accentSoftBorder = Color(0xFF243568)
    val success = Color(0xFF34C77B)
    val warning = Color(0xFFF59E0B)
    val danger = Color(0xFFEF4444)
    val dangerSoft = Color(0xFF2D1515)
    val dangerSoftBorder = Color(0xFF4A1D1D)

    /** Session HUD over remote video (`hud`, `hud_border`, `hud_hover`, `hud_text`, `hud_muted`, `hud_tip`). */
    val hud = Color(0xEB0D1117)
    val hudBorder = Color(0x1FFFFFFF)
    val hudHover = Color(0x1AFFFFFF)
    val hudText = Color(0xFFC2C6D8)
    val hudMuted = Color(0xFF8B90A0)
    val hudTip = Color(0xFF161B2C)

    /** Remote video letterbox. */
    val video = Color.Black

    /** Local cursor arrow drawn over the video. */
    val cursorFill = Color.White
    val cursorEdge = Color.Black

    /** Dims the video under a dialog. */
    val scrim = Color(0x99000000)

    /** Primary button / brand gradient (`accent` -> `accent_end`). */
    val accentGradient: Brush get() = Brush.linearGradient(listOf(accent, accentEnd))
}

/** `sp::*` spacing scale and the semantic gaps built on it. */
object Space {
    val s4 = 4.dp
    val s8 = 8.dp
    val s12 = 12.dp
    val s16 = 16.dp
    val s24 = 24.dp
    val s48 = 48.dp

    val window = s24
    val block = s24
    val field = s16
    val label = s8
    val inline = s8
    val tight = s4
    val controlX = s12
    val rowX = s16
    val buttonX = s16
}

/** `size::*` control heights and fixed sizes. */
object Size {
    val large = 40.dp
    val default = 36.dp
    val compact = 32.dp
    val small = 24.dp
    val row = 56.dp
    val dot = 8.dp
    val check = 16.dp
    val pill = 48.dp
    val overlayW = 360.dp

    /** Home screen column on tablets / landscape. */
    val homeW = 480.dp
    val panelW = 320.dp
    val panelMaxH = 360.dp
    val cursor = 16.dp

    /** Zoomed picture: room for the buttons at its edges, and the cursor's distance from them. */
    val edge = 64.dp
    val spinner = 16.dp

    /** Toolbar handle when the toolbar is hidden (`PILL` x `S16`). */
    val handleW = pill
    val handleH = 16.dp

    /** Minimum finger target for keys on the extra-keys bar. */
    val key = 40.dp
}

/** `icon::*`: 16 / 20 / 24. */
object IconSize {
    val s = 16.dp
    val m = 20.dp
    val l = 24.dp
}

/** Borders: 1 px hairline (cards, inputs), `FOCUS_RING` = 2. */
object Stroke {
    val hairline = 1.dp
    val focus = 2.dp
}

/** `radius::*`. */
object Radius {
    val sm = RoundedCornerShape(4.dp)
    val md = RoundedCornerShape(8.dp)
    val lg = RoundedCornerShape(12.dp)
    val full = RoundedCornerShape(50)
}

/** `dur::*` (ms). */
object Dur {
    const val FAST = 120
    const val BASE = 180
    const val SLOW = 280
    const val COPIED = 1200
}

/** `text::*` (Segoe UI -> system sans, Cascadia Mono -> system monospace). */
object Type {
    private fun ui(size: Int, line: Int, w: Int, track: Double = 0.0) = TextStyle(
        fontSize = size.sp,
        lineHeight = line.sp,
        fontWeight = FontWeight(w),
        letterSpacing = (size * track).sp,
    )

    private fun mono(size: Int, line: Int, w: Int, track: Double) = TextStyle(
        fontFamily = FontFamily.Monospace,
        fontSize = size.sp,
        lineHeight = line.sp,
        fontWeight = FontWeight(w),
        letterSpacing = (size * track).sp,
    )

    val caption = ui(11, 16, 400)
    val captionStrong = ui(11, 16, 600)

    /** `OVERLINE`: caps + 0.06 tracking (uppercase the string itself). */
    val overline = ui(11, 16, 600, 0.06)
    val small = ui(12, 16, 400)
    val smallStrong = ui(12, 16, 600)
    val body = ui(13, 20, 400)
    val bodyStrong = ui(13, 20, 600)
    val buttonLg = ui(15, 20, 600)
    val subtitle = ui(15, 20, 700)
    val title = ui(18, 24, 700)
    val monoSm = mono(11, 16, 400, 0.0)
    val monoMd = mono(15, 20, 400, 0.12)
    val monoLg = mono(18, 24, 400, 0.06)
    val monoStrong = mono(13, 20, 700, 0.0)
    val display = mono(22, 28, 700, 0.06)
}

@Composable
fun ArchDeskTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = darkColorScheme(
            primary = Palette.accent,
            onPrimary = Palette.onAccent,
            background = Palette.canvas,
            onBackground = Palette.text,
            surface = Palette.surface,
            onSurface = Palette.text,
            surfaceVariant = Palette.input,
            onSurfaceVariant = Palette.text3,
            outline = Palette.border,
            error = Palette.danger,
        ),
        shapes = Shapes(small = Radius.sm, medium = Radius.md, large = Radius.lg),
        typography = Typography(bodyMedium = Type.body, bodyLarge = Type.monoMd),
        content = content,
    )
}
