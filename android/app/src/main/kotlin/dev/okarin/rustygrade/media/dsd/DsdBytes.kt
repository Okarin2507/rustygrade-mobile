package dev.okarin.rustygrade.media.dsd

/**
 * Pure byte helpers shared by the DSD extractors (no Media3 types, so they are unit-testable on a
 * plain JVM).
 */
internal object DsdBytes {

    /** `REVERSE[b]` = `b` with its 8 bits mirrored (LSB-first DSF data -> MSB-first DSD_U8). */
    val REVERSE: ByteArray = ByteArray(256) { v ->
        var r = 0
        for (bit in 0 until 8) if (v and (1 shl bit) != 0) r = r or (0x80 ushr bit)
        r.toByte()
    }

    /** [n] rounded up to a multiple of [Dsd.FRAME_ALIGN]. */
    fun alignFrames(n: Int): Int = (n + Dsd.FRAME_ALIGN - 1) / Dsd.FRAME_ALIGN * Dsd.FRAME_ALIGN

    /** Microseconds at the start of byte frame [frameIndex] (8 DSD samples per byte frame). */
    fun frameTimeUs(frameIndex: Long, dsdRate: Int): Long = frameIndex * 8_000_000L / dsdRate

    /** The byte frame playing at [timeUs] (rounded down). */
    fun timeToFrame(timeUs: Long, dsdRate: Int): Long = timeUs * dsdRate / 8_000_000L

    /**
     * Interleaves one DSF block group (`channels` planar blocks of [blockSize] bytes, block c =
     * channel c) into DSD_U8 frames in [dst]. Only the first [validBytes] of each block are audio
     * (the rest of the last group is zero padding and must not be emitted); the output is padded to
     * [alignFrames] with [Dsd.SILENCE_BYTE]. Returns the number of bytes written to [dst], which
     * must hold `alignFrames(validBytes) * channels`.
     */
    fun interleaveBlockGroup(
        src: ByteArray,
        blockSize: Int,
        channels: Int,
        validBytes: Int,
        lsbFirst: Boolean,
        dst: ByteArray,
    ): Int {
        val frames = alignFrames(validBytes)
        for (c in 0 until channels) {
            val base = c * blockSize
            var o = c
            if (lsbFirst) {
                for (i in 0 until validBytes) {
                    dst[o] = REVERSE[src[base + i].toInt() and 0xFF]
                    o += channels
                }
            } else {
                for (i in 0 until validBytes) {
                    dst[o] = src[base + i]
                    o += channels
                }
            }
        }
        dst.fill(Dsd.SILENCE_BYTE, validBytes * channels, frames * channels)
        return frames * channels
    }
}
