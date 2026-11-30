package dev.okarin.rustygrade.media.dsd

import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.ParserException
import androidx.media3.common.util.ParsableByteArray
import androidx.media3.common.util.UnstableApi
import androidx.media3.common.util.Util
import androidx.media3.extractor.Extractor
import androidx.media3.extractor.ExtractorInput
import androidx.media3.extractor.ExtractorOutput
import androidx.media3.extractor.PositionHolder
import androidx.media3.extractor.SeekMap
import androidx.media3.extractor.SeekPoint
import androidx.media3.extractor.TrackOutput

/**
 * Extracts Philips DSDIFF (`.dff`) files: a big-endian IFF `"FRM8"` form of type `"DSD "` whose
 * chunks have 64-bit sizes and are padded to even length. Uncompressed sound data (`"DSD "` chunk)
 * is already byte-interleaved and MSB-first, so it streams straight into the [TrackOutput] in
 * samples of [CHUNK_FRAMES] byte frames. DST-compressed files are rejected.
 */
@UnstableApi
class DffExtractor : Extractor {

    private lateinit var output: ExtractorOutput
    private var trackOutput: TrackOutput? = null

    private val header = ParsableByteArray(HEADER_BYTES)
    private var headerState = STATE_FORM
    private var formEnd = 0L
    private var chunkPos = 0L

    private var channels = 0
    private var dsdRate = 0

    // Sound data; dataStart < 0 until the "DSD " chunk is found.
    private var dataStart = -1L
    private var usableBytes = 0L
    private var chunkBytes = 0
    private var pending = 0
    private var silence = ParsableByteArray()

    override fun sniff(input: ExtractorInput): Boolean {
        val b = ParsableByteArray(HEADER_BYTES)
        if (!input.peekFully(b.data, 0, HEADER_BYTES, true)) return false
        if (b.readString(4) != "FRM8") return false
        b.skipBytes(8)
        return b.readString(4) == "DSD "
    }

    override fun init(output: ExtractorOutput) {
        this.output = output
    }

    override fun read(input: ExtractorInput, seekPosition: PositionHolder): Int =
        if (dataStart < 0) readHeader(input, seekPosition) else readData(input, seekPosition)

    private fun readHeader(input: ExtractorInput, seekPosition: PositionHolder): Int {
        val expected = if (headerState == STATE_FORM) 0L else chunkPos
        if (input.position != expected) {
            // Resuming after a load error mid-chunk, or after a seek before the header was parsed.
            seekPosition.position = expected
            return Extractor.RESULT_SEEK
        }
        val h = header.data
        if (headerState == STATE_FORM) {
            input.readFully(h, 0, HEADER_BYTES)
            header.setPosition(0)
            val id = header.readString(4)
            val size = header.readLong()
            if (id != "FRM8" || header.readString(4) != "DSD " || size < 4) {
                throw ParserException.createForMalformedContainer("DFF: not a DSD FRM8 form", null)
            }
            formEnd = 12 + size
            chunkPos = HEADER_BYTES.toLong()
            headerState = STATE_CHUNK
            return Extractor.RESULT_CONTINUE
        }
        if (chunkPos + CHUNK_HEADER > formEnd) {
            throw ParserException.createForMalformedContainer("DFF: no sound data chunk", null)
        }
        input.readFully(h, 0, CHUNK_HEADER)
        header.setPosition(0)
        val id = header.readString(4)
        val size = header.readLong()
        if (size < 0) throw ParserException.createForMalformedContainer("DFF: bad chunk size", null)
        val payloadStart = chunkPos + CHUNK_HEADER
        val next = payloadStart + size + (size and 1L)
        when (id) {
            "PROP" -> {
                if (size > MAX_PROP) throw ParserException.createForMalformedContainer("DFF: PROP too large", null)
                val prop = ParsableByteArray(size.toInt())
                input.readFully(prop.data, 0, size.toInt())
                parseProp(prop)
                if (size and 1L != 0L) input.skipFully(1)
            }
            "DSD " -> {
                if (channels <= 0 || dsdRate <= 0) {
                    throw ParserException.createForMalformedContainer("DFF: sound data before PROP", null)
                }
                startData(payloadStart, size)
                return Extractor.RESULT_CONTINUE
            }
            "DST " -> throw ParserException.createForUnsupportedContainerFeature("DFF: DST compression")
            else -> {
                val skip = next - payloadStart
                if (skip > MAX_SKIP) {
                    chunkPos = next
                    seekPosition.position = next
                    return Extractor.RESULT_SEEK
                }
                input.skipFully(skip.toInt())
            }
        }
        chunkPos = next
        return Extractor.RESULT_CONTINUE
    }

    private fun parseProp(prop: ParsableByteArray) {
        if (prop.bytesLeft() < 4 || prop.readString(4) != "SND ") return // not a sound property chunk
        while (prop.bytesLeft() >= CHUNK_HEADER) {
            val id = prop.readString(4)
            val size = prop.readLong()
            if (size < 0 || size > prop.bytesLeft()) {
                throw ParserException.createForMalformedContainer("DFF: bad PROP sub-chunk $id", null)
            }
            val start = prop.position
            when (id) {
                "FS  " -> {
                    val rate = prop.readUnsignedInt()
                    if (rate <= 0L || rate > Int.MAX_VALUE) {
                        throw ParserException.createForMalformedContainer("DFF: sample rate $rate", null)
                    }
                    dsdRate = rate.toInt()
                }
                "CHNL" -> {
                    val ch = prop.readUnsignedShort()
                    if (ch < 1 || ch > MAX_CHANNELS) {
                        throw ParserException.createForMalformedContainer("DFF: $ch channels", null)
                    }
                    channels = ch
                }
                "CMPR" -> {
                    val type = prop.readString(4)
                    if (type != "DSD ") {
                        throw ParserException.createForUnsupportedContainerFeature("DFF compression '$type'")
                    }
                }
            }
            val end = start + size.toInt() + (size.toInt() and 1)
            prop.setPosition(minOf(end, prop.limit()))
        }
    }

    private fun startData(start: Long, size: Long) {
        dataStart = start
        usableBytes = size / channels * channels // drop a partial trailing byte frame
        chunkBytes = CHUNK_FRAMES * channels
        pending = 0
        silence = ParsableByteArray(ByteArray(Dsd.FRAME_ALIGN * channels) { Dsd.SILENCE_BYTE })
        val frames = usableBytes / channels
        val durationUs = Util.scaleLargeTimestamp(frames * 8, C.MICROS_PER_SECOND, dsdRate.toLong())
        if (trackOutput == null) {
            val track = output.track(0, C.TRACK_TYPE_AUDIO)
            track.format(
                Format.Builder()
                    .setSampleMimeType(Dsd.MIME)
                    .setSampleRate(dsdRate)
                    .setChannelCount(channels)
                    .setAverageBitrate(dsdRate * channels)
                    .setMaxInputSize(chunkBytes)
                    .build(),
            )
            trackOutput = track
            output.seekMap(DffSeekMap(start, channels, frames, dsdRate, durationUs))
            output.endTracks()
        }
    }

    private fun readData(input: ExtractorInput, seekPosition: PositionHolder): Int {
        val pos = input.position
        if (pending == 0 && pos < dataStart) {
            val gap = dataStart - pos
            if (gap > MAX_SKIP) {
                seekPosition.position = dataStart
                return Extractor.RESULT_SEEK
            }
            input.skipFully(gap.toInt())
            return Extractor.RESULT_CONTINUE
        }
        val rel = pos - pending - dataStart
        if (rel >= usableBytes) return Extractor.RESULT_END_OF_INPUT // before the alignment check: the end is unaligned
        if (pending == 0 && rel % chunkBytes != 0L) {
            seekPosition.position = dataStart + rel / chunkBytes * chunkBytes
            return Extractor.RESULT_SEEK
        }
        val track = trackOutput ?: return Extractor.RESULT_END_OF_INPUT
        val size = minOf(chunkBytes.toLong(), usableBytes - rel).toInt()
        val n = track.sampleData(input, size - pending, true)
        if (n == C.RESULT_END_OF_INPUT) {
            if (pending > 0) finishSample(track, rel)
            return Extractor.RESULT_END_OF_INPUT
        }
        pending += n
        if (pending == size) finishSample(track, rel)
        return Extractor.RESULT_CONTINUE
    }

    /** Pads the [pending] bytes at data offset [rel] to whole aligned frames and commits them. */
    private fun finishSample(track: TrackOutput, rel: Long) {
        val frames = DsdBytes.alignFrames((pending + channels - 1) / channels)
        val total = frames * channels
        var pad = total - pending
        while (pad > 0) {
            val n = minOf(pad, silence.limit())
            silence.setPosition(0)
            track.sampleData(silence, n)
            pad -= n
        }
        track.sampleMetadata(
            DsdBytes.frameTimeUs(rel / channels, dsdRate),
            C.BUFFER_FLAG_KEY_FRAME,
            total,
            0,
            null,
        )
        pending = 0
    }

    override fun seek(position: Long, timeUs: Long) {
        // The sample queue drops a partly written sample on seek.
        pending = 0
        if (dataStart < 0) {
            headerState = STATE_FORM
            chunkPos = 0
        }
    }

    override fun release() = Unit

    private class DffSeekMap(
        private val dataStart: Long,
        private val channels: Int,
        private val frames: Long,
        private val dsdRate: Int,
        private val durationUs: Long,
    ) : SeekMap {
        private val chunkCount = (frames + CHUNK_FRAMES - 1) / CHUNK_FRAMES

        override fun isSeekable() = chunkCount > 0
        override fun getDurationUs() = durationUs
        override fun getSeekPoints(timeUs: Long): SeekMap.SeekPoints {
            if (chunkCount <= 0) return SeekMap.SeekPoints(SeekPoint(0, dataStart))
            val frame = DsdBytes.timeToFrame(timeUs.coerceAtLeast(0), dsdRate)
            val k = (frame / CHUNK_FRAMES).coerceIn(0, chunkCount - 1)
            val first = point(k)
            if (first.timeUs >= timeUs || k + 1 >= chunkCount) return SeekMap.SeekPoints(first)
            return SeekMap.SeekPoints(first, point(k + 1))
        }

        private fun point(k: Long): SeekPoint {
            val frame = k * CHUNK_FRAMES
            return SeekPoint(DsdBytes.frameTimeUs(frame, dsdRate), dataStart + frame * channels)
        }
    }

    private companion object {
        /** Byte frames per sample (a multiple of [Dsd.FRAME_ALIGN]). */
        const val CHUNK_FRAMES = 4096
        const val HEADER_BYTES = 16
        const val CHUNK_HEADER = 12
        const val STATE_FORM = 0
        const val STATE_CHUNK = 1
        const val MAX_PROP = 1 shl 20
        const val MAX_SKIP = 1L shl 20
        const val MAX_CHANNELS = 8
    }
}
