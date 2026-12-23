package exchange.emerald.phone.ui

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.colorspace.ColorSpaces
import androidx.compose.ui.text.ExperimentalTextApi
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.Font
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontVariation
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.sp
import exchange.emerald.phone.R
import kotlin.math.cos
import kotlin.math.sin

/** DESIGN.md's palette, in its own notation. Locked: see the rule there. */
fun oklch(l: Double, c: Double, h: Double, alpha: Float = 1f): Color {
    val rad = Math.toRadians(h)
    return Color(l.toFloat(), (c * cos(rad)).toFloat(), (c * sin(rad)).toFloat(), alpha, ColorSpaces.Oklab).convert(ColorSpaces.Srgb)
}

object Emerald {
    val bg = oklch(0.16, 0.012, 158.0)
    val surface = oklch(0.20, 0.014, 158.0)
    val surface2 = oklch(0.24, 0.016, 158.0)
    val border = oklch(0.30, 0.020, 158.0)
    val text = oklch(0.94, 0.008, 158.0)
    val muted = oklch(0.70, 0.012, 158.0)
    val subtle = oklch(0.52, 0.014, 158.0)
    val emerald = oklch(0.62, 0.180, 158.0)
    val emeraldBg = oklch(0.30, 0.080, 158.0)
    val hairline = emerald.copy(alpha = 0.30f)
    val danger = oklch(0.62, 0.180, 25.0)
    val frost = oklch(0.94, 0.008, 158.0, 0.10f)
    val scrim = oklch(0.06, 0.005, 158.0, 0.72f)
}

@OptIn(ExperimentalTextApi::class)
private fun grotesk(w: FontWeight) = Font(R.font.space_grotesk, w, variationSettings = FontVariation.Settings(FontVariation.weight(w.weight)))
private val Grotesk = FontFamily(grotesk(FontWeight.Medium), grotesk(FontWeight.SemiBold), grotesk(FontWeight.Bold))

/** Line height and tracking in sp, not em: Material's text field blends styles
 *  and cannot mix the two units. */
private fun voice(size: Float, line: Float, tracking: Float = 0f, weight: FontWeight = FontWeight.Normal, family: FontFamily = FontFamily.Default, color: Color = Emerald.text) =
    TextStyle(color, size.sp, weight, fontFamily = family, letterSpacing = (size * tracking).sp, lineHeight = (size * line).sp)

/** The two voices: display speaks tight, chrome speaks wide in capitals. */
object Type {
    val display = voice(32f, 1.05f, -0.02f, FontWeight.Bold, Grotesk)
    val heading = voice(24f, 1.15f, -0.02f, FontWeight.Bold, Grotesk)
    val title = voice(18f, 1.2f, -0.01f, FontWeight.SemiBold, Grotesk)
    val body = voice(16f, 1.5f)
    val small = voice(14f, 1.4f, color = Emerald.muted)
    val label = voice(12f, 1.3f, 0.14f, FontWeight.Medium, Grotesk)
    val mono = voice(14f, 1.4f, 0.04f, family = FontFamily.Monospace, color = Emerald.muted).copy(fontFeatureSettings = "tnum")
}

/** Dark only: DESIGN.md has no light theme. */
@Composable
fun EmeraldTheme(content: @Composable () -> Unit) = MaterialTheme(
    colorScheme = darkColorScheme(
        primary = Emerald.emerald, onPrimary = Emerald.text,
        secondaryContainer = Emerald.emeraldBg, onSecondaryContainer = Emerald.emerald,
        background = Emerald.bg, onBackground = Emerald.text,
        surface = Emerald.surface, onSurface = Emerald.text,
        surfaceVariant = Emerald.surface2, onSurfaceVariant = Emerald.muted,
        surfaceContainer = Emerald.surface, surfaceContainerHigh = Emerald.surface2,
        outline = Emerald.border, outlineVariant = Emerald.border,
        error = Emerald.danger, onError = Emerald.text,
    ),
    typography = Typography(bodyLarge = Type.body, bodySmall = Type.small, bodyMedium = Type.small, titleMedium = Type.title, labelMedium = Type.label, labelLarge = Type.label),
    content = content,
)
