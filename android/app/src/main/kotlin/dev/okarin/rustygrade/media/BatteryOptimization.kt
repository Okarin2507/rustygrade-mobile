package dev.okarin.rustygrade.media

import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.PowerManager
import android.provider.Settings
import java.util.Locale

/**
 * Helpers for steering the user away from battery optimisation, which aggressive OEM power
 * managers use to freeze or kill the player during Direct USB playback (see [UsbKeepAlive]).
 *
 * Uses only the generic settings screen ([Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS]),
 * so no `REQUEST_IGNORE_BATTERY_OPTIMIZATIONS` permission is needed.
 */
object BatteryOptimization {
    /** True when the system already exempts this app from battery optimisation (Doze/App Standby). */
    fun isIgnoring(context: Context): Boolean {
        val pm = context.getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return false
        return try {
            pm.isIgnoringBatteryOptimizations(context.packageName)
        } catch (_: Throwable) {
            false
        }
    }

    /**
     * Intent for the battery optimisation list. Some OEM builds lack that screen: [openSettings]
     * then falls back to this app's details page (resolving it up front would need a `<queries>`
     * manifest entry). Carries [Intent.FLAG_ACTIVITY_NEW_TASK] so it starts from any context.
     */
    @Suppress("UNUSED_PARAMETER")
    fun settingsIntent(context: Context): Intent =
        Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)

    /**
     * Starts [settingsIntent], falling back to the app details page if the first activity fails to
     * start. Returns false if neither could be opened.
     */
    fun openSettings(context: Context): Boolean {
        for (intent in listOf(settingsIntent(context), appDetailsIntent(context))) {
            try {
                context.startActivity(intent)
                return true
            } catch (_: ActivityNotFoundException) {
            } catch (_: SecurityException) {
            }
        }
        return false
    }

    /** A short hint for OEMs known to kill background audio despite the exemption, else null. */
    fun oemHint(): String? {
        val m = Build.MANUFACTURER.orEmpty().lowercase(Locale.ROOT)
        return when {
            m.contains("huawei") || m.contains("honor") ->
                "Huawei/Honor: Settings > Battery > App launch > Rustygrade > Manage manually, allow Run in background."
            m.contains("xiaomi") || m.contains("redmi") || m.contains("poco") ->
                "Xiaomi: Settings > Apps > Rustygrade > Battery saver > No restrictions, and enable Autostart."
            m.contains("oppo") || m.contains("realme") || m.contains("oneplus") ->
                "Oppo/Realme/OnePlus: Settings > Battery > Rustygrade > Allow background activity (or Don't optimise)."
            m.contains("vivo") || m.contains("iqoo") ->
                "Vivo/iQOO: Settings > Battery > Background power consumption > Rustygrade > Allow."
            m.contains("samsung") ->
                "Samsung: Settings > Apps > Rustygrade > Battery > Unrestricted, and remove it from Sleeping apps."
            else -> null
        }
    }

    private fun appDetailsIntent(context: Context): Intent =
        Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", context.packageName, null))
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
}
