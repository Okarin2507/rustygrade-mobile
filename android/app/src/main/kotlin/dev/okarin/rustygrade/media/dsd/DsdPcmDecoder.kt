package dev.okarin.rustygrade.media.dsd

import androidx.media3.common.util.UnstableApi
import androidx.media3.decoder.DecoderException
import androidx.media3.decoder.DecoderInputBuffer
import androidx.media3.decoder.SimpleDecoder
import androidx.media3.decoder.SimpleDecoderOutputBuffer
import uniffi.rustygrade_ffi.DsdDecodeException
import uniffi.rustygrade_ffi.DsdPcmDecoder as RustDsdPcmDecoder

/**
 * Media3 decoder turning DSD_U8 samples (see [Dsd]) into interleaved little-endian
 * `C.ENCODING_PCM_32BIT` through the Rust decimator. Output buffers carry their input's timestamp;
 * the filter's [latencyUs] is not compensated (well under a millisecond).
 *
 * Build it with [create], which validates the rates before the decode thread starts.
 */
@UnstableApi
class DsdToPcmMediaDecoder private constructor(
    private val rust: RustDsdPcmDecoder,
    val channels: Int,
    val outRate: Int,
    initialInputSize: Int,
) : SimpleDecoder<DecoderInputBuffer, SimpleDecoderOutputBuffer, DecoderException>(
    emptySlots<DecoderInputBuffer>(),
    emptySlots<SimpleDecoderOutputBuffer>(),
) {
    private var input = ByteArray(0)

    init {
        setInitialInputBufferSize(initialInputSize)
    }

    val latencyUs: Long get() = rust.latencyUs().toLong()

    override fun getName(): String = NAME

    override fun createInputBuffer() = DecoderInputBuffer(DecoderInputBuffer.BUFFER_REPLACEMENT_MODE_DIRECT)

    override fun createOutputBuffer() = SimpleDecoderOutputBuffer { releaseOutputBuffer(it) }

    override fun createUnexpectedDecodeException(error: Throwable) =
        DecoderException("Unexpected DSD decode error", error)

    override fun decode(
        inputBuffer: DecoderInputBuffer,
        outputBuffer: SimpleDecoderOutputBuffer,
        reset: Boolean,
    ): DecoderException? {
        if (reset) rust.reset() // first buffer after a flush (seek)
        val data = inputBuffer.data ?: return null
        val size = data.remaining()
        if (input.size != size) input = ByteArray(size) // samples are nearly always one size
        data.get(input)
        val pcm = rust.process(input)
        if (pcm.isEmpty()) {
            outputBuffer.shouldBeSkipped = true
            return null
        }
        val out = outputBuffer.init(inputBuffer.timeUs, pcm.size)
        out.put(pcm)
        out.flip()
        return null
    }

    override fun release() {
        super.release() // joins the decode thread, so no decode() is running below
        rust.destroy()
    }

    companion object {
        const val NAME = "rustygrade-dsd-pcm"
        private const val DEFAULT_INPUT_SIZE = 64 * 1024

        /** DSD's 0 dB reference is 50 % modulation. */
        private const val GAIN_DB = 6f

        @Throws(DecoderException::class)
        fun create(dsdRate: Int, channels: Int, outRate: Int, maxInputSize: Int): DsdToPcmMediaDecoder {
            val rust = try {
                RustDsdPcmDecoder(dsdRate.toUInt(), channels.toUShort(), outRate.toUInt(), GAIN_DB)
            } catch (e: DsdDecodeException) {
                throw DecoderException("DSD$dsdRate x$channels -> $outRate Hz: ${e.message}", e)
            }
            val inputSize = if (maxInputSize > 0) maxInputSize else DEFAULT_INPUT_SIZE
            return DsdToPcmMediaDecoder(rust, channels, outRate, inputSize)
        }
    }
}

/** Buffer slots for [SimpleDecoder], which fills every one via createInputBuffer/createOutputBuffer. */
@Suppress("UNCHECKED_CAST")
private inline fun <reified T> emptySlots(): Array<T> = arrayOfNulls<T>(DSD_DECODER_BUFFERS) as Array<T>

private const val DSD_DECODER_BUFFERS = 16
