package dev.okarin.rustygrade.ui

import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.okarin.rustygrade.media.BatteryOptimization
import dev.okarin.rustygrade.media.PlaybackHub
import dev.okarin.rustygrade.media.UsbDsdMode
import dev.okarin.rustygrade.media.UsbStatus
import dev.okarin.rustygrade.media.dsd.Dsd
import dev.okarin.rustygrade.ui.components.Divider
import dev.okarin.rustygrade.ui.components.OrbitButton
import dev.okarin.rustygrade.ui.components.OrbitChip
import dev.okarin.rustygrade.ui.screens.SettingLabel
import dev.okarin.rustygrade.ui.screens.ToggleRow
import dev.okarin.rustygrade.ui.theme.Orbit
import dev.okarin.rustygrade.ui.theme.OrbitType
import dev.okarin.rustygrade.ui.theme.Space
import dev.okarin.rustygrade.ui.theme.caps
import dev.okarin.rustygrade.ui.theme.hud
import dev.okarin.rustygrade.ui.theme.hudNext
import dev.okarin.rustygrade.ui.theme.label
import uniffi.rustygrade_ffi.UsbDsdTransport
import uniffi.rustygrade_ffi.UsbHardwareVolumeDto
import uniffi.rustygrade_ffi.eqPresets
import java.util.Locale
import kotlin.math.abs

/** Audio controls: 10-band EQ and presets, ReplayGain mode and userspace Direct USB DAC driver. */
@Composable
fun AudioSettings() {
    val env = LocalEnv.current
    val settings by env.library.settings.collectAsStateWithLifecycle()
    val usb by PlaybackHub.usb.collectAsStateWithLifecycle()
    val usbVol by PlaybackHub.usbVolume.collectAsStateWithLifecycle()
    val presets = remember { eqPresets() }
    val s = settings ?: return

    Column(verticalArrangement = Arrangement.spacedBy(Space.M)) {
        ToggleRow("EQ 10-BAND", s.eqEnabled, { env.library.setEq(it, s.eqPreset) })
        Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(Space.Compact)) {
            presets.forEach { preset ->
                OrbitChip(
                    label = label(preset.name),
                    active = s.eqPreset.equals(preset.name, ignoreCase = true),
                    onClick = { env.library.setEq(true, preset.name) },
                )
            }
        }

        Divider()
        SettingLabel("REPLAYGAIN")
        Row(horizontalArrangement = Arrangement.spacedBy(Space.Compact)) {
            listOf("no" to "OFF", "track" to "TRACK", "album" to "ALBUM").forEach { (mode, label) ->
                OrbitChip(label, active = s.replayGain == mode, onClick = { env.library.setReplayGain(mode) })
            }
        }

        Divider()
        ToggleRow(
            "DIRECT USB DAC",
            s.usbBitPerfect,
            { env.library.setUsbBitPerfect(it) },
            caption = "Bit-perfect UAC1/UAC2 output. ReplayGain via DAC hardware.",
        )
        Text(
            usbLabel(usb, usbVol, s.replayGain),
            color = when (usb) {
                is UsbStatus.Active -> Orbit.Teal
                is UsbStatus.Ready, is UsbStatus.PermissionRequired, is UsbStatus.UnsupportedRate -> Orbit.Caution
                is UsbStatus.Failed -> Orbit.Danger
                else -> Orbit.TextDim
            },
            style = OrbitType.Hud,
        )
        if (usb is UsbStatus.PermissionRequired) {
            OrbitButton(
                "GRANT USB ACCESS",
                onClick = { env.playback.requestUsbPermission() },
                primary = true,
            )
        }
        usbNote(usb, usbVol)?.let { Text(it, color = Orbit.TextDim, style = OrbitType.Body) }
        if (s.usbBitPerfect) UsbAdvancedSettings(s.usbDsdMode, s.usbWarmupMs, s.usbKeepAlive)
    }
}

/** DSD output, start-up silence and background protection of the Direct USB driver. */
@Composable
private fun UsbAdvancedSettings(dsdMode: String, warmupMs: Int, keepAlive: Boolean) {
    val env = LocalEnv.current
    val context = LocalContext.current
    var batteryUnrestricted by remember { mutableStateOf(BatteryOptimization.isIgnoring(context)) }
    // Coming back from the system battery screen: show the new state.
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) {
        batteryUnrestricted = BatteryOptimization.isIgnoring(context)
    }

    SettingLabel("DSD OUTPUT")
    Row(
        Modifier.horizontalScroll(rememberScrollState()),
        horizontalArrangement = Arrangement.spacedBy(Space.Compact),
    ) {
        listOf(
            UsbDsdMode.AUTO to "AUTO",
            UsbDsdMode.NATIVE to "NATIVE",
            UsbDsdMode.DOP to "DoP",
            UsbDsdMode.PCM to "PCM",
        ).forEach { (mode, label) ->
            OrbitChip(label, active = dsdMode == mode.key, onClick = { env.library.setUsbDsdMode(mode.key) })
        }
    }
    Text(
        when (UsbDsdMode.parse(dsdMode)) {
            UsbDsdMode.AUTO -> "Native DSD when the DAC has it, otherwise decoded to PCM."
            UsbDsdMode.NATIVE -> "Native DSD only; DACs without it get PCM."
            UsbDsdMode.DOP -> "DSD over PCM. Only for DACs that support DoP: others play it as noise."
            UsbDsdMode.PCM -> "Always decode DSD to PCM at a rate the DAC runs natively."
        },
        color = Orbit.TextDim,
        style = OrbitType.Body,
    )

    SettingLabel("START-UP SILENCE")
    Row(
        Modifier.horizontalScroll(rememberScrollState()),
        horizontalArrangement = Arrangement.spacedBy(Space.Compact),
    ) {
        listOf(0 to "OFF", 150 to "150 MS", 300 to "300 MS", 500 to "500 MS", 1000 to "1 S").forEach { (ms, label) ->
            OrbitChip(label, active = warmupMs == ms, onClick = { env.library.setUsbWarmupMs(ms) })
        }
    }
    Text(
        "Silence sent while the DAC locks to a new rate, so it does not swallow the first notes. " +
            "The DAC is also muted during the switch to avoid clicks. DSD uses twice as long.",
        color = Orbit.TextDim,
        style = OrbitType.Body,
    )

    ToggleRow(
        "BACKGROUND KEEP-ALIVE",
        keepAlive,
        { env.library.setUsbKeepAlive(it) },
        caption = "Inaudible system audio while Direct USB plays, so the phone does not kill or throttle playback.",
    )
    if (!batteryUnrestricted) {
        Text(
            "Battery optimization is on for Rustygrade: it may stop playback with the screen off. " +
                (BatteryOptimization.oemHint() ?: "Set battery usage to Unrestricted."),
            color = Orbit.Caution,
            style = OrbitType.Body,
        )
        OrbitButton("BATTERY SETTINGS", onClick = { BatteryOptimization.openSettings(context) })
    }
}

/** `DSD64` for DSD rates, `44.1 kHz` for PCM. */
private fun rateLabel(rateHz: Int): String = if (Dsd.isDsdRate(rateHz)) Dsd.label(rateHz) else formatKhz(rateHz)

private fun formatKhz(rateHz: Int): String =
    if (rateHz % 1000 == 0) "${rateHz / 1000} kHz" else "%.1f kHz".format(Locale.US, rateHz / 1000.0)

private fun usbLabel(status: UsbStatus, usbVol: UsbHardwareVolumeDto?, rgMode: String): String {
    val sep = Orbit.pick(" // ", " · ")
    return when (status) {
        UsbStatus.Off -> hud("USB: OFF")
        UsbStatus.NoDevice -> hud("USB: NO DAC CONNECTED")
        is UsbStatus.PermissionRequired -> "USB: ${status.device}$sep${hudNext("PERMISSION REQUIRED")}"
        is UsbStatus.Ready ->
            "USB: ${status.uacVersion} ${Orbit.pick("DIRECT READY", "direct ready")}$sep${status.device}$sep${hudNext("WAITING FOR PLAYBACK")}"
        is UsbStatus.Active -> {
            val fb = if (status.hasFeedback) "+FB" else ""
            val dspNote = when {
                usbVol == null -> hudNext("EQ/REPLAYGAIN BYPASSED")
                abs(usbVol.replayGainDb) > 0.01f ->
                    "${hudNext("EQ BYPASSED")}${sep}RG ${String.format(Locale.US, "%+.1f dB", usbVol.replayGainDb)} HW"
                rgMode != "no" -> "${hudNext("EQ BYPASSED")}${sep}${Orbit.pick("RG VIA DAC HW", "RG via DAC hardware")}"
                else -> hudNext("EQ BYPASSED")
            }
            val format = when (status.dsdTransport) {
                UsbDsdTransport.NATIVE -> "${hudNext("NATIVE")} ${Dsd.label(status.dsdRate)}"
                UsbDsdTransport.DOP -> "DoP ${Dsd.label(status.dsdRate)} @ ${caps(formatKhz(status.sampleRate))}"
                null -> "${caps(formatKhz(status.sampleRate))}$sep${hudNext("${status.bitResolution}-BIT")}"
            }
            "USB: ${Orbit.pick("BIT-PERFECT", "bit-perfect")} (${status.uacVersion} ${status.syncMode}$fb)$sep${status.device}$sep" +
                "$format$sep$dspNote"
        }
        is UsbStatus.UnsupportedRate ->
            "USB: ${status.device}$sep${caps(rateLabel(status.trackRate))} ${Orbit.pick("NOT SUPPORTED BY DAC", "not supported by DAC")}$sep${hudNext("SYSTEM OUTPUT")}"
        is UsbStatus.Failed -> "USB: ${hudNext("FAILED")}$sep${status.reason}"
    }
}

private fun usbNote(status: UsbStatus, usbVol: UsbHardwareVolumeDto?): String? = when (status) {
    is UsbStatus.PermissionRequired -> "Allow USB access to claim the DAC directly."
    is UsbStatus.Ready -> {
        val rates = status.supportedRates.takeIf { it.isNotEmpty() }?.joinToString(", ") { formatKhz(it) }
        rates?.let { "DAC rates: $it." }
    }
    is UsbStatus.Active ->
        if (usbVol != null) {
            "AudioFlinger bypassed. Volume & ReplayGain via DAC hardware."
        } else {
            "AudioFlinger bypassed. Fixed DAC level (ReplayGain off)."
        }
    is UsbStatus.UnsupportedRate -> {
        val rates = status.supportedRates.takeIf { it.isNotEmpty() }?.joinToString(", ") { formatKhz(it) } ?: "unknown"
        "${rateLabel(status.trackRate)} unsupported by DAC ($rates). Using system output."
    }
    else -> null
}
