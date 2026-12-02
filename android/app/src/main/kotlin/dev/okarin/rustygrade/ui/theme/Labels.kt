package dev.okarin.rustygrade.ui.theme

import androidx.compose.material3.LocalTextStyle
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import java.util.Locale

/** Words that keep their spelling in a sentence-case label (the desktop list, `theme/label.rs`). */
private val FIXED = listOf(
    "AAC", "AIFF", "ALAC", "ALSA", "API", "APIs", "APE", "BPM", "CAA", "CD", "CPU", "DAC", "dB", "DoP", "DSD", "EQ", "FLAC", "Hz", "HW", "ID", "iTunes", "JSON",
    "kbps", "kHz", "KuGou", "LRC", "LRCLIB", "LUFS", "M3U", "M3U8", "MP3", "MusicBrainz", "NetEase", "OEM", "OGG", "OK", "OVH", "PCM", "PEQ",
    "ReplayGain", "RG", "UAC", "URL", "USB", "WAV", "WMA", "ZIP", "Deezer", "Discogs", "Rustygrade", "Lonetrail", "Material", "Android",
).associateBy { it.lowercase(Locale.ROOT) }

private val WORD = Regex("[\\p{L}\\p{N}]+")

/** A HUD label: all caps, no lowercase letter. */
internal fun isHud(s: String): Boolean = s.any(Char::isLetter) && s.none(Char::isLowerCase)

/** `"BATTERY OPTIMISATION"` to `"Battery optimisation"`, `"ERROR // SAVE"` to `"Error · save"`. */
internal fun sentenceCase(label: String, continues: Boolean = false): String {
    val s = label.replace('_', ' ').replace(" // ", " · ")
    var first = !continues
    return WORD.replace(s) { m ->
        val word = m.value
        val before = s.substring(0, m.range.first).trimEnd()
        val starts = first || before.endsWith('.') || before.endsWith('!') || before.endsWith('?')
        first = false
        // `A-Z`: a single letter joined by a hyphen keeps its capital.
        val joined = word.length == 1 && (
            s.getOrNull(m.range.last + 1) == '-' || s.getOrNull(m.range.first - 1) == '-'
            )
        if (joined) return@replace word.uppercase(Locale.ROOT)
        FIXED[word.lowercase(Locale.ROOT)]
            ?: word.lowercase(Locale.ROOT).let { if (starts) it.replaceFirstChar(Char::titlecase) else it }
    }
}

/**
 * An all-caps HUD label as the active theme words it. Text with any lowercase letter is returned
 * unchanged. Never pass user metadata.
 */
fun hud(s: String): String = if (Orbit.isMaterial && isHud(s)) sentenceCase(s) else s

/** [hud] for a part that continues a line (`USB: … · waiting for playback`): no leading capital. */
fun hudNext(s: String): String = if (Orbit.isMaterial && isHud(s)) sentenceCase(s, continues = true) else s

/**
 * A banner's text, worded when it is drawn: a banner still on screen follows a theme switch. [build]
 * reads the theme, so call [text] in composition.
 */
class Notice(private val build: () -> String) {
    val text: String get() = build()
}

/** Text Lonetrail shows in capitals (metadata and status lines); Material keeps it as written. */
fun caps(s: String): String = if (Orbit.isMaterial) s else s.uppercase()

/** A short static label Lonetrail shows in capitals, in sentence case in Material. */
fun label(s: String): String = hud(s.uppercase())

/** A HUD label: [hud] wording, otherwise a plain Material text. */
@Composable
fun HudText(
    text: String,
    modifier: Modifier = Modifier,
    color: Color = Color.Unspecified,
    style: TextStyle = LocalTextStyle.current,
    textAlign: TextAlign? = null,
    maxLines: Int = Int.MAX_VALUE,
    overflow: TextOverflow = TextOverflow.Clip,
) {
    androidx.compose.material3.Text(
        hud(text),
        modifier,
        color = color,
        style = style,
        textAlign = textAlign,
        maxLines = maxLines,
        overflow = overflow,
    )
}
