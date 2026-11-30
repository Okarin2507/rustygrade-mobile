package dev.okarin.rustygrade.media.dsd

import androidx.annotation.OptIn
import androidx.media3.common.Format
import androidx.media3.common.util.UnstableApi

/**
 * Conventions shared by the DSD extractors, the DSD -> PCM renderer and the USB sink.
 *
 * A DSD track is exposed to Media3 as a [Format] with:
 * - `sampleMimeType` = [MIME] (an `audio/` type, so audio renderers consider it),
 * - `sampleRate` = the 1-bit DSD rate per channel (2_822_400 for DSD64),
 * - `channelCount` = channels, `pcmEncoding` left unset.
 *
 * Every sample buffer holds interleaved "DSD_U8" byte frames: one byte per channel per 8 DSD
 * samples, most significant bit = earliest sample, channel order as in the file. A sample's size is
 * always a whole multiple of `4 * channelCount` bytes (the extractor pads the very last one with
 * DSD silence, [SILENCE_BYTE]), so a sink packing 32-bit DSD words never has a stranded remainder.
 */
object Dsd {
    const val MIME = "audio/x-rustygrade-dsd"

    /** Balanced 1-bit idle pattern: DSD "silence" (an all-zero stream is full-scale DC). */
    const val SILENCE_BYTE: Byte = 0x69

    /** DSD64 at the 44.1 kHz family base rate. */
    const val DSD64_RATE = 2_822_400

    /** Byte-frame alignment of every sample buffer, in byte frames. */
    const val FRAME_ALIGN = 4

    @OptIn(UnstableApi::class)
    fun isDsd(format: Format?): Boolean = format?.sampleMimeType == MIME

    /** `DSD64`, `DSD128`, ... (48 kHz-family rates map onto their multiple of 48 kHz). */
    fun label(dsdRate: Int): String = when {
        dsdRate <= 0 -> "DSD"
        dsdRate % 44_100 == 0 -> "DSD${dsdRate / 44_100}"
        dsdRate % 48_000 == 0 -> "DSD${dsdRate / 48_000}"
        else -> "DSD"
    }

    /** True for a scanned track rate that can only be a DSD bit rate (>= 1 MHz). */
    fun isDsdRate(rate: Int): Boolean = rate >= 1_000_000
}
