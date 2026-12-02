package dev.okarin.rustygrade.ui.theme

import android.content.Context
import android.content.res.Configuration
import androidx.core.content.edit

/** The theme part of the settings, as the first frame needs it. */
data class ThemeChoice(val material: Boolean, val colorScheme: String) {
    /** Dark or light on this [config]. Lonetrail is always dark. */
    fun isDark(config: Configuration): Boolean = when {
        !material -> true
        colorScheme == "dark" -> true
        colorScheme == "light" -> false
        else -> config.uiMode and Configuration.UI_MODE_NIGHT_MASK == Configuration.UI_MODE_NIGHT_YES
    }
}

/**
 * A copy of the theme settings that can be read before the Rust settings are loaded, so a cold start
 * does not show Lonetrail first. The settings file stays the source of truth.
 */
object ThemePrefs {
    private const val FILE = "theme"
    private const val MATERIAL = "material"
    private const val SCHEME = "scheme"

    private fun prefs(context: Context) =
        context.applicationContext.getSharedPreferences(FILE, Context.MODE_PRIVATE)

    fun read(context: Context): ThemeChoice = prefs(context).run {
        ThemeChoice(getBoolean(MATERIAL, false), getString(SCHEME, null) ?: "system")
    }

    fun write(context: Context, choice: ThemeChoice) {
        if (read(context) == choice) return
        prefs(context).edit {
            putBoolean(MATERIAL, choice.material)
            putString(SCHEME, choice.colorScheme)
        }
    }
}
