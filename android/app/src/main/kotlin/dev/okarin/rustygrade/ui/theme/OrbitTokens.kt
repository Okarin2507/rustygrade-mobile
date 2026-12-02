package dev.okarin.rustygrade.ui.theme

import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.Immutable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.RectangleShape
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.lerp
import androidx.compose.ui.unit.dp
import uniffi.rustygrade_ffi.MaterialSchemeInfo

/** Which component shapes, type and ornaments are drawn (the desktop `Decor`). */
enum class Decor { Lonetrail, Material }

/** Corner shapes by component: hard edges in Lonetrail, the Material scale otherwise. */
@Immutable
data class OrbitShapes(
    val tag: Shape,
    val row: Shape,
    val field: Shape,
    val cover: Shape,
    val card: Shape,
    val menu: Shape,
    val panel: Shape,
    val dialog: Shape,
    val sheet: Shape,
    /** Buttons and chips. */
    val control: Shape,
) {
    companion object {
        val Square = OrbitShapes(
            RectangleShape, RectangleShape, RectangleShape, RectangleShape, RectangleShape,
            RectangleShape, RectangleShape, RectangleShape, RectangleShape, RectangleShape,
        )
        val Material = OrbitShapes(
            tag = RoundedCornerShape(8.dp),
            row = RoundedCornerShape(8.dp),
            field = RoundedCornerShape(12.dp),
            cover = RoundedCornerShape(8.dp),
            card = RoundedCornerShape(12.dp),
            menu = RoundedCornerShape(12.dp),
            panel = RoundedCornerShape(16.dp),
            dialog = RoundedCornerShape(28.dp),
            sheet = RoundedCornerShape(topStart = 28.dp, topEnd = 28.dp),
            control = CircleShape,
        )
    }
}

/** The part of a theme that is not a color. */
@Immutable
data class OrbitStyle(val decor: Decor, val dark: Boolean, val shapes: OrbitShapes)

/** Every color the UI draws with, by role. Lonetrail names; the Material values follow the desktop map. */
@Immutable
data class OrbitTokens(
    val decor: Decor,
    val dark: Boolean,
    val shapes: OrbitShapes,
    val void: Color,
    val panel: Color,
    val panelDeep: Color,
    val card: Color,
    val raised: Color,
    val hover: Color,
    val line: Color,
    val lineSoft: Color,
    /** "On" states and meters. */
    val teal: Color,
    val green: Color,
    /** Brand highlight and hearts. */
    val orange: Color,
    /** Selection and focus. */
    val gold: Color,
    val text: Color,
    val textDim: Color,
    val textMute: Color,
    val danger: Color,
    /** Attention without an error. */
    val caution: Color,
    /** Main action fill. */
    val primary: Color,
    val onPrimary: Color,
    /** Selected chips, tabs and navigation entries. */
    val activeContainer: Color,
    val onActiveContainer: Color,
    val activeBorder: Color,
    /** Text field background. */
    val field: Color,
) {
    val isMaterial: Boolean get() = decor == Decor.Material
    val style: OrbitStyle get() = OrbitStyle(decor, dark, shapes)

    companion object {
        /** The Orbit Terminal palette, adapted from `reference/theme.rs` for mobile contrast. */
        val Lonetrail = OrbitTokens(
            decor = Decor.Lonetrail,
            dark = true,
            shapes = OrbitShapes.Square,
            void = Color(0xFF08080A),
            panel = Color(0xFF121215),
            panelDeep = Color(0xFF0D0D10),
            card = Color(0xFF17171B),
            raised = Color(0xFF1D1D22),
            hover = Color(0xFF28282F),
            line = Color(0xFF34343C),
            lineSoft = Color(0xFF25252B),
            teal = Color(0xFF4FD6BE),
            green = Color(0xFF4ADE6B),
            orange = Color(0xFFFF6B35),
            gold = Color(0xFFE8C060),
            text = Color(0xFFF2EFE8),
            textDim = Color(0xFFB5B2AA),
            textMute = Color(0xFF87847D),
            danger = Color(0xFFEF5B5B),
            caution = Color(0xFFE8C060),
            primary = Color(0xFFF2EFE8),
            onPrimary = Color(0xFF08080A),
            activeContainer = Color(0xFFE8C060).copy(alpha = Alpha.Tint),
            onActiveContainer = Color(0xFFE8C060),
            activeBorder = Color(0xFFE8C060),
            field = Color(0xFF121215),
        )

        /** Material 3 roles, the same map as the desktop `Tokens::material`. */
        fun material(s: MaterialSchemeInfo): OrbitTokens {
            val surface = c(s.surface)
            val variant = c(s.onSurfaceVariant)
            val primary = c(s.primary)
            return OrbitTokens(
                decor = Decor.Material,
                dark = s.dark,
                shapes = OrbitShapes.Material,
                void = surface,
                panel = c(s.surfaceContainerLow),
                panelDeep = c(s.surfaceContainer),
                card = c(s.surfaceContainerLow),
                raised = c(s.surfaceContainerHigh),
                hover = c(s.surfaceContainerHighest),
                line = c(s.outlineVariant),
                lineSoft = lerp(c(s.outlineVariant), surface, 0.45f),
                teal = primary,
                green = primary,
                orange = c(s.tertiary),
                gold = primary,
                text = c(s.onSurface),
                textDim = variant,
                textMute = lerp(variant, surface, 0.16f),
                danger = c(s.error),
                caution = c(s.tertiary),
                primary = primary,
                onPrimary = c(s.onPrimary),
                activeContainer = c(s.secondaryContainer),
                onActiveContainer = c(s.onSecondaryContainer),
                activeBorder = Color.Transparent,
                field = c(s.surfaceContainerHighest),
            )
        }

        private fun c(rgb: UInt) = colorOfRgb(rgb.toLong())

        /** Colors between [a] and [b]; shapes and decoration are already [b]'s. */
        fun blend(a: OrbitTokens, b: OrbitTokens, t: Float): OrbitTokens =
            if (t >= 1f) {
                b
            } else {
                b.copy(
                    void = lerp(a.void, b.void, t),
                    panel = lerp(a.panel, b.panel, t),
                    panelDeep = lerp(a.panelDeep, b.panelDeep, t),
                    card = lerp(a.card, b.card, t),
                    raised = lerp(a.raised, b.raised, t),
                    hover = lerp(a.hover, b.hover, t),
                    line = lerp(a.line, b.line, t),
                    lineSoft = lerp(a.lineSoft, b.lineSoft, t),
                    teal = lerp(a.teal, b.teal, t),
                    green = lerp(a.green, b.green, t),
                    orange = lerp(a.orange, b.orange, t),
                    gold = lerp(a.gold, b.gold, t),
                    text = lerp(a.text, b.text, t),
                    textDim = lerp(a.textDim, b.textDim, t),
                    textMute = lerp(a.textMute, b.textMute, t),
                    danger = lerp(a.danger, b.danger, t),
                    caution = lerp(a.caution, b.caution, t),
                    primary = lerp(a.primary, b.primary, t),
                    onPrimary = lerp(a.onPrimary, b.onPrimary, t),
                    activeContainer = lerp(a.activeContainer, b.activeContainer, t),
                    onActiveContainer = lerp(a.onActiveContainer, b.onActiveContainer, t),
                    activeBorder = lerp(a.activeBorder, b.activeBorder, t),
                    field = lerp(a.field, b.field, t),
                )
            }
    }
}
