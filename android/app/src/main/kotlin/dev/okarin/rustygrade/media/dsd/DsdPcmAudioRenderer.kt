package dev.okarin.rustygrade.media.dsd

import android.os.Handler
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.util.UnstableApi
import androidx.media3.common.util.Util
import androidx.media3.decoder.CryptoConfig
import androidx.media3.exoplayer.audio.AudioRendererEventListener
import androidx.media3.exoplayer.audio.AudioSink
import androidx.media3.exoplayer.audio.DecoderAudioRenderer

/**
 * Plays DSD tracks on sinks that cannot take DSD by decoding them to 32-bit PCM at
 * `pcmRateFor(dsdRate, channels)` Hz (0 = cannot decode this track). Add it after the
 * MediaCodec audio renderer, so a sink that accepts DSD directly keeps the bit-perfect path.
 */
@UnstableApi
class DsdPcmAudioRenderer(
    eventHandler: Handler?,
    eventListener: AudioRendererEventListener?,
    audioSink: AudioSink,
    private val pcmRateFor: (dsdRate: Int, channels: Int) -> Int,
) : DecoderAudioRenderer<DsdToPcmMediaDecoder>(eventHandler, eventListener, audioSink) {

    override fun getName(): String = "DsdPcmAudioRenderer"

    override fun supportsFormatInternal(format: Format): Int {
        if (!Dsd.isDsd(format)) return C.FORMAT_UNSUPPORTED_TYPE
        val rate = pcmRate(format)
        if (rate <= 0) return C.FORMAT_UNSUPPORTED_SUBTYPE
        if (!sinkSupportsFormat(Util.getPcmFormat(C.ENCODING_PCM_32BIT, format.channelCount, rate))) {
            return C.FORMAT_UNSUPPORTED_SUBTYPE
        }
        return C.FORMAT_HANDLED
    }

    override fun createDecoder(format: Format, cryptoConfig: CryptoConfig?): DsdToPcmMediaDecoder =
        DsdToPcmMediaDecoder.create(format.sampleRate, format.channelCount, pcmRate(format), format.maxInputSize)

    override fun getOutputFormat(decoder: DsdToPcmMediaDecoder): Format =
        Util.getPcmFormat(C.ENCODING_PCM_32BIT, decoder.channels, decoder.outRate)

    private fun pcmRate(format: Format): Int {
        if (format.sampleRate <= 0 || format.channelCount <= 0) return 0
        return pcmRateFor(format.sampleRate, format.channelCount)
    }
}
