package dev.okarin.rustygrade.media

import uniffi.rustygrade_ffi.UsbDsdTransport
import uniffi.rustygrade_ffi.dsdPcmRate

/** User preference for DSD on a Direct USB DAC (settings key `AndroidUsbDsdMode`). */
enum class UsbDsdMode(val key: String) {
    /** Native DSD when the DAC exposes it, otherwise PCM (never DoP: a DAC that does not detect
     *  DoP plays it as loud noise, and its descriptors cannot tell us). */
    AUTO("auto"),

    /** Native DSD only, otherwise PCM. */
    NATIVE("native"),

    /** DoP (DSD over 24-bit PCM) for DACs that support it without native DSD; else PCM. */
    DOP("dop"),

    /** Always decode DSD to PCM. */
    PCM("pcm"),
    ;

    companion object {
        fun parse(key: String?): UsbDsdMode = entries.firstOrNull { it.key == key } ?: AUTO
    }
}

/** How one DSD track reaches the DAC. */
sealed interface UsbDsdRoute {
    /** Untouched DSD on the DAC's native-DSD alternate setting. */
    data object Native : UsbDsdRoute

    /** Untouched DSD bits packed as DoP. */
    data object Dop : UsbDsdRoute

    /** Decoded to PCM at [rate] (a rate the DAC runs natively). */
    data class Pcm(val rate: Int) : UsbDsdRoute

    val transport: UsbDsdTransport?
        get() = when (this) {
            Native -> UsbDsdTransport.NATIVE
            Dop -> UsbDsdTransport.DOP
            is Pcm -> null
        }
}

object UsbDsdRouting {
    /**
     * Highest PCM rate DSD is decoded to. Above it the decimator keeps only its first stage and
     * DSD's large ultrasonic noise would reach the DAC almost untouched.
     */
    const val MAX_PCM_RATE = 176_400

    /**
     * Picks the route for [dsdRate] / [channels] under [mode]. [supports] asks the DAC whether a
     * transport works; [dacRates] are the PCM rates it runs. Null when nothing can play it.
     */
    fun route(
        mode: UsbDsdMode,
        dsdRate: Int,
        channels: Int,
        dacRates: List<Int>,
        supports: (UsbDsdTransport) -> Boolean,
    ): UsbDsdRoute? {
        when (mode) {
            UsbDsdMode.AUTO, UsbDsdMode.NATIVE -> if (supports(UsbDsdTransport.NATIVE)) return UsbDsdRoute.Native
            UsbDsdMode.DOP -> if (supports(UsbDsdTransport.DOP)) return UsbDsdRoute.Dop
            UsbDsdMode.PCM -> Unit
        }
        if (channels <= 0 || dsdRate <= 0) return null
        val rate = pcmRate(dsdRate, dacRates)
        return if (rate > 0) UsbDsdRoute.Pcm(rate) else null
    }

    /** Best decimated PCM rate the DAC runs (0 if none). An empty [dacRates] accepts any rate. */
    fun pcmRate(dsdRate: Int, dacRates: List<Int>): Int =
        dsdPcmRate(dsdRate.toUInt(), MAX_PCM_RATE.toUInt(), dacRates.map { it.toUInt() }).toInt()
}
