package dev.okarin.rustygrade.ui.theme

import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.animate
import androidx.compose.animation.core.tween
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.ColorScheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.State
import androidx.compose.runtime.compositionLocalOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.lerp
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.sp
import kotlin.math.pow
import uniffi.rustygrade_ffi.MaterialSchemeInfo

/**
 * The color roles the UI is drawn with. Backed by snapshot state, so composition, layout and draw
 * code that reads a role is redone when [OrbitTheme] switches themes; a value kept in a plain `val`
 * or an unkeyed `remember` would go stale.
 */
object Orbit {
    var tokens: OrbitTokens by mutableStateOf(OrbitTokens.Lonetrail)
        private set

    /** What a cover change leaves alone: code that only asks about it skips the color fades. */
    private var style: OrbitStyle by mutableStateOf(OrbitTokens.Lonetrail.style)

    val isMaterial get() = style.decor == Decor.Material
    val isDark get() = style.dark
    val shapes get() = style.shapes

    /** Switches to [next]. Never call it during composition. */
    internal fun apply(next: OrbitTokens) {
        if (style != next.style) style = next.style
        tokens = next
    }

    private var started = false

    /**
     * Sets the theme of the process's first frame, before any composition. A later activity keeps the
     * theme it finds; [OrbitTheme] fades it if the choice has changed.
     */
    fun start(choice: ThemeChoice, dark: Boolean) {
        if (started) return
        started = true
        val next = if (choice.material) {
            OrbitTokens.material(materialInfo(DefaultAccent, vivid = true, dark))
        } else {
            OrbitTokens.Lonetrail
        }
        apply(next)
    }

    val Void get() = tokens.void
    val Panel get() = tokens.panel
    val PanelDeep get() = tokens.panelDeep
    val Card get() = tokens.card
    val Raised get() = tokens.raised
    val Hover get() = tokens.hover
    val Line get() = tokens.line
    val LineSoft get() = tokens.lineSoft
    val Teal get() = tokens.teal

    /** Terminal "online" LED green. */
    val Green get() = tokens.green
    val Orange get() = tokens.orange
    val Gold get() = tokens.gold
    val Text get() = tokens.text
    val TextDim get() = tokens.textDim
    val TextMute get() = tokens.textMute
    val Danger get() = tokens.danger
    val Caution get() = tokens.caution
    val Primary get() = tokens.primary
    val OnPrimary get() = tokens.onPrimary
    val ActiveContainer get() = tokens.activeContainer
    val OnActiveContainer get() = tokens.onActiveContainer
    val ActiveBorder get() = tokens.activeBorder
    val Field get() = tokens.field

    /** [color] as the outline of a surface: Material separates surfaces by tone and draws none. */
    fun outline(color: Color): Color = if (isMaterial) Color.Transparent else color

    /** `lonetrail` or `material`, by the active theme. */
    fun <T> pick(lonetrail: T, material: T): T = if (isMaterial) material else lonetrail

    /** Orbit's default accent / glow when there is no (colorful) cover. */
    val DefaultAccent = Color(0xFFFF6B35)
    val DefaultGlow = Color(0xFFD95626)
}

/** The current accent (follows the playing cover when "Dynamic Cover Accent" is on). */
val LocalAccent = compositionLocalOf { Orbit.DefaultAccent }

/** The ambient glow color that goes with the accent. */
val LocalGlow = compositionLocalOf { Orbit.DefaultGlow }

val Mono = FontFamily.Monospace
val Sans = FontFamily.SansSerif

private fun mono(size: Int, weight: FontWeight = FontWeight.Normal, tracking: Double = 0.0, lineHeight: Int = size + 4) =
    TextStyle(fontFamily = Mono, fontSize = size.sp, fontWeight = weight, letterSpacing = tracking.sp, lineHeight = lineHeight.sp)

private fun sans(size: Int, weight: FontWeight = FontWeight.Normal, lineHeight: Int = size + 6) =
    TextStyle(fontFamily = Sans, fontSize = size.sp, fontWeight = weight, lineHeight = lineHeight.sp)

private val OrbitTypography = Typography(
    displayLarge = mono(32, FontWeight.Bold, lineHeight = 38),
    displayMedium = mono(28, FontWeight.Bold, lineHeight = 34),
    displaySmall = mono(24, FontWeight.Bold, lineHeight = 30),
    headlineLarge = sans(24, FontWeight.Bold, lineHeight = 30),
    headlineMedium = sans(21, FontWeight.Bold, lineHeight = 27),
    headlineSmall = sans(18, FontWeight.Bold, lineHeight = 24),
    titleLarge = sans(17, FontWeight.Bold, lineHeight = 23),
    titleMedium = sans(15, FontWeight.SemiBold, lineHeight = 20),
    titleSmall = sans(13, FontWeight.SemiBold, lineHeight = 18),
    bodyLarge = sans(15, FontWeight.Normal, lineHeight = 22),
    bodyMedium = sans(14, FontWeight.Normal, lineHeight = 20),
    bodySmall = sans(12, FontWeight.Normal, lineHeight = 17),
    labelLarge = mono(12, FontWeight.Bold, 1.0, lineHeight = 16),
    labelMedium = mono(11, FontWeight.Bold, 0.8, lineHeight = 15),
    labelSmall = mono(10, FontWeight.Bold, 0.8, lineHeight = 14),
)

/** Hard edges everywhere, like the desktop UI. */
private val SquareShapes = Shapes(
    extraSmall = RoundedCornerShape(0),
    small = RoundedCornerShape(0),
    medium = RoundedCornerShape(0),
    large = RoundedCornerShape(0),
    extraLarge = RoundedCornerShape(0),
)

private val MaterialTypography = Typography()
private val MaterialShapes = Shapes()

/**
 * The app theme: Lonetrail, or Material 3 generated from the cover's accent ([seed], the Orbit seed
 * when it is not [vivid]). A change fades the colors over 400 ms; shapes and type switch at once.
 */
@Composable
fun OrbitTheme(
    accent: Color = Orbit.DefaultAccent,
    glow: Color = Orbit.DefaultGlow,
    material: Boolean = false,
    dark: Boolean = true,
    seed: Color = accent,
    vivid: Boolean = true,
    motion: Boolean = true,
    content: @Composable () -> Unit,
) {
    val info = remember(material, dark, seed, vivid) {
        if (material) materialInfo(seed, vivid, dark) else null
    }
    val target = remember(info) { info?.let(OrbitTokens::material) ?: OrbitTokens.Lonetrail }
    // Every step recomposes what is on screen, so the fade is a few steps, not one per frame.
    LaunchedEffect(target) {
        val from = Orbit.tokens
        if (from == target) return@LaunchedEffect
        if (motion) {
            var shown = 0
            animate(0f, 1f, animationSpec = tween(Motion.AccentFadeMs, easing = Motion.Ease.CubicOut)) { t, _ ->
                val step = (t * FADE_STEPS).toInt()
                if (step > shown && step < FADE_STEPS) {
                    shown = step
                    Orbit.apply(OrbitTokens.blend(from, target, step / FADE_STEPS.toFloat()))
                }
            }
        }
        Orbit.apply(target)
    }

    val uiAccent = if (info != null) target.primary else accent
    // The cover's glow is made for dark surfaces; on light ones it would swallow dark text.
    val uiGlow = if (info != null && !info.dark) colorOfRgb(info.primaryContainer.toLong()) else glow
    val scheme = if (info != null) {
        remember(info) { materialColors(info) }
    } else {
        remember(accent) {
            val t = OrbitTokens.Lonetrail
            darkColorScheme(
                primary = accent,
                onPrimary = readableTextOn(accent),
                secondary = t.teal,
                onSecondary = t.void,
                tertiary = t.gold,
                background = t.void,
                onBackground = t.text,
                surface = t.panel,
                onSurface = t.text,
                surfaceVariant = t.card,
                onSurfaceVariant = t.textDim,
                surfaceContainer = t.raised,
                surfaceContainerHigh = t.raised,
                surfaceContainerHighest = t.hover,
                outline = t.line,
                outlineVariant = t.lineSoft,
                error = t.danger,
            )
        }
    }
    CompositionLocalProvider(LocalAccent provides uiAccent, LocalGlow provides uiGlow) {
        MaterialTheme(
            colorScheme = scheme,
            typography = if (info != null) MaterialTypography else OrbitTypography,
            shapes = if (info != null) MaterialShapes else SquareShapes,
            content = content,
        )
    }
}

private const val FADE_STEPS = 8

private fun materialInfo(seed: Color, vivid: Boolean, dark: Boolean): MaterialSchemeInfo =
    uniffi.rustygrade_ffi.materialScheme(seed.toRgb(), vivid, dark)

private fun materialColors(s: MaterialSchemeInfo): ColorScheme {
    fun c(rgb: UInt) = colorOfRgb(rgb.toLong())
    val base = if (s.dark) darkColorScheme() else lightColorScheme()
    return base.copy(
        primary = c(s.primary),
        onPrimary = c(s.onPrimary),
        primaryContainer = c(s.primaryContainer),
        onPrimaryContainer = c(s.onPrimaryContainer),
        inversePrimary = c(s.inversePrimary),
        secondary = c(s.secondary),
        onSecondary = c(s.onSecondary),
        secondaryContainer = c(s.secondaryContainer),
        onSecondaryContainer = c(s.onSecondaryContainer),
        tertiary = c(s.tertiary),
        onTertiary = c(s.onTertiary),
        tertiaryContainer = c(s.tertiaryContainer),
        onTertiaryContainer = c(s.onTertiaryContainer),
        error = c(s.error),
        onError = c(s.onError),
        errorContainer = c(s.errorContainer),
        onErrorContainer = c(s.onErrorContainer),
        background = c(s.surface),
        onBackground = c(s.onSurface),
        surface = c(s.surface),
        onSurface = c(s.onSurface),
        surfaceVariant = c(s.surfaceContainerHighest),
        onSurfaceVariant = c(s.onSurfaceVariant),
        surfaceTint = c(s.primary),
        inverseSurface = c(s.inverseSurface),
        inverseOnSurface = c(s.inverseOnSurface),
        outline = c(s.outline),
        outlineVariant = c(s.outlineVariant),
        surfaceDim = c(s.surfaceDim),
        surfaceBright = c(s.surfaceBright),
        surfaceContainerLowest = c(s.surfaceContainerLowest),
        surfaceContainerLow = c(s.surfaceContainerLow),
        surfaceContainer = c(s.surfaceContainer),
        surfaceContainerHigh = c(s.surfaceContainerHigh),
        surfaceContainerHighest = c(s.surfaceContainerHighest),
    )
}

/** 400 ms ease-out-cubic, the fade the desktop `AccentAnimator` uses between covers. */
@Composable
fun animatedAccent(target: Color): State<Color> =
    animateColorAsState(target, tween(Motion.AccentFadeMs, easing = Motion.Ease.CubicOut), label = "accent")

fun Color.withAlpha(alpha: Float): Color = copy(alpha = alpha)

/** `0xRRGGBB` from the Rust palette to an opaque [Color]. */
fun colorOfRgb(rgb: Long): Color = Color(0xFF000000 or (rgb and 0xFFFFFF))

/** `0xRRGGBB`, the form the Rust side takes. */
fun Color.toRgb(): UInt = (toArgb() and 0xFFFFFF).toUInt()

/** WCAG relative luminance of an sRGB color. */
fun relativeLuminance(c: Color): Float {
    fun lin(v: Float) = if (v <= 0.04045f) v / 12.92f else ((v + 0.055f) / 1.055f).pow(2.4f)
    return 0.2126f * lin(c.red) + 0.7152f * lin(c.green) + 0.0722f * lin(c.blue)
}

/** WCAG contrast ratio of two colors. */
fun contrastRatio(a: Color, b: Color): Float {
    val la = relativeLuminance(a)
    val lb = relativeLuminance(b)
    return (maxOf(la, lb) + 0.05f) / (minOf(la, lb) + 0.05f)
}

/** The text color (void or light) that reads better on [bg]. */
fun readableTextOn(bg: Color): Color {
    val (dark, light) = OrbitTokens.Lonetrail.void to OrbitTokens.Lonetrail.text
    return if (contrastRatio(bg, dark) >= contrastRatio(bg, light)) dark else light
}

/** Keeps [accent] when it meets [minContrast] on [bg]; otherwise moves it toward [Orbit.Text]. */
fun readableAccentOn(bg: Color, accent: Color, minContrast: Float = 4.5f): Color {
    if (contrastRatio(bg, accent) >= minContrast) return accent
    for (step in 1..10) {
        val candidate = lerp(accent, Orbit.Text, step / 10f)
        if (contrastRatio(bg, candidate) >= minContrast) return candidate
    }
    return Orbit.Text
}

/** [readableAccentOn] memoized per (bg, accent): the contrast search runs once per accent change. */
@Composable
fun rememberReadableAccentOn(bg: Color, accent: Color = LocalAccent.current): Color =
    remember(bg, accent, Orbit.Text) { readableAccentOn(bg, accent) }

/**
 * Hair spaces between the characters of a short static header (the desktop `tracked()`): wide HUD
 * labels. Never apply it to user metadata.
 */
fun tracked(s: String): String = if (Orbit.isMaterial) hud(s) else s.toList().joinToString(" ")

/** Rounds an icon button so its press ripple is a circle in Material. Lonetrail keeps the square one. */
fun Modifier.iconClip(): Modifier = if (Orbit.isMaterial) clip(CircleShape) else this
