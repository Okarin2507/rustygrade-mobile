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
 * Extracts Sony DSF (`.dsf`) files: little-endian chunks `"DSD "`, `"fmt "`, `"data"`, then an
 * optional ID3 tag (ignored). Sound data is stored as block groups, one block of `blockSize` bytes
 * per channel; every group becomes one interleaved DSD_U8 sample (see [Dsd]).
 */
@UnstableApi
class DsfExtractor : Extractor {

    private lateinit var output: ExtractorOutput
    private var trackOutput: TrackOutput? = null

    private val scratch = ParsableByteArray(MAX_FMT_SIZE)

    // Parsed header; dataStart < 0 until the header has been read.
    private var dataStart = -1L
    private var channels = 0
    private var dsdRate = 0
    private var lsbFirst = false
    private var blockSize = 0
    private var groupSize = 0
    private var bytesPerChannel = 0L
    private var groupCount = 0L
    private var durationUs = C.TIME_UNSET

    // One block group as read from the file, its interleaved conversion, and how much is read.
    private var groupBuf = ByteArray(0)
    private var outBuf = ByteArray(0)
    private val sample = ParsableByteArray()
    private var filled = 0

    override fun sniff(input: ExtractorInput): Boolean {
        val b = ParsableByteArray(32)
        if (!input.peekFully(b.data, 0, 32, true)) return false
        return b.readString(4) == "DSD " &&
            b.readLittleEndianLong() == DSD_CHUNK_SIZE &&
            b.apply { position = DSD_CHUNK_SIZE.toInt() }.readString(4) == "fmt "
    }

    override fun init(output: ExtractorOutput) {
        this.output = output
    }

    override fun read(input: ExtractorInput, seekPosition: PositionHolder): Int {
        if (dataStart < 0) {
            if (input.position != 0L) {
                seekPosition.position = 0
                return Extractor.RESULT_SEEK
            }
            readHeader(input)
            return Extractor.RESULT_CONTINUE
        }
        return readGroup(input, seekPosition)
    }

    private fun readHeader(input: ExtractorInput) {
        val h = scratch.data
        input.readFully(h, 0, DSD_CHUNK_SIZE.toInt())
        scratch.setPosition(0)
        if (scratch.readString(4) != "DSD " || scratch.readLittleEndianLong() != DSD_CHUNK_SIZE) {
            throw ParserException.createForMalformedContainer("DSF: missing DSD chunk", null)
        }
        var fmtSeen = false
        while (true) {
            input.readFully(h, 0, CHUNK_HEADER)
            scratch.setPosition(0)
            val id = scratch.readString(4)
            val size = scratch.readLittleEndianLong()
            val payload = size - CHUNK_HEADER
            if (payload < 0) throw ParserException.createForMalformedContainer("DSF: bad chunk size", null)
            when (id) {
                "fmt " -> {
                    if (payload < FMT_PAYLOAD_MIN || payload > MAX_FMT_SIZE) {
                        throw ParserException.createForMalformedContainer("DSF: bad fmt size $size", null)
                    }
                    input.readFully(h, 0, payload.toInt())
                    parseFmt()
                    fmtSeen = true
                }
                "data" -> {
                    if (!fmtSeen) throw ParserException.createForMalformedContainer("DSF: data before fmt", null)
                    startData(input.position, payload)
                    return
                }
                else -> {
                    if (payload > MAX_SKIP) throw ParserException.createForMalformedContainer("DSF: chunk $id", null)
                    input.skipFully(payload.toInt())
                }
            }
        }
    }

    private fun parseFmt() {
        scratch.setPosition(0)
        scratch.skipBytes(4) // format version
        val formatId = scratch.readLittleEndianUnsignedInt()
        scratch.skipBytes(4) // channel type
        val ch = scratch.readLittleEndianUnsignedInt()
        val rate = scratch.readLittleEndianUnsignedInt()
        val bits = scratch.readLittleEndianUnsignedInt()
        val samples = scratch.readLittleEndianLong()
        val block = scratch.readLittleEndianUnsignedInt()
        if (formatId != 0L) throw ParserException.createForUnsupportedContainerFeature("DSF format id $formatId")
        if (bits != 1L && bits != 8L) throw ParserException.createForUnsupportedContainerFeature("DSF bits $bits")
        if (ch !in 1L..MAX_CHANNELS || rate <= 0L || rate > Int.MAX_VALUE || block !in 1L..MAX_BLOCK || samples < 0) {
            throw ParserException.createForMalformedContainer("DSF fmt: ch=$ch rate=$rate block=$block", null)
        }
        channels = ch.toInt()
        dsdRate = rate.toInt()
        lsbFirst = bits == 1L
        blockSize = block.toInt()
        groupSize = blockSize * channels
        bytesPerChannel = (samples + 7) / 8
    }

    private fun startData(start: Long, dataSize: Long) {
        // The sample count is authoritative; the data size only caps it (it never covers the ID3).
        val bySize = dataSize / groupSize
        if (bytesPerChannel == 0L) bytesPerChannel = bySize * blockSize
        val byCount = (bytesPerChannel + blockSize - 1) / blockSize
        groupCount = minOf(byCount, bySize)
        bytesPerChannel = minOf(bytesPerChannel, groupCount * blockSize)
        durationUs = Util.scaleLargeTimestamp(bytesPerChannel * 8, C.MICROS_PER_SECOND, dsdRate.toLong())
        dataStart = start
        groupBuf = ByteArray(groupSize)
        val maxSample = DsdBytes.alignFrames(blockSize) * channels
        outBuf = ByteArray(maxSample)
        filled = 0
        if (trackOutput == null) {
            val track = output.track(0, C.TRACK_TYPE_AUDIO)
            track.format(
                Format.Builder()
                    .setSampleMimeType(Dsd.MIME)
                    .setSampleRate(dsdRate)
                    .setChannelCount(channels)
                    .setAverageBitrate(dsdRate * channels)
                    .setMaxInputSize(maxSample)
                    .build(),
            )
            trackOutput = track
            output.seekMap(DsfSeekMap(start, groupSize.toLong(), blockSize, groupCount, dsdRate, durationUs))
            output.endTracks()
        }
    }

    private fun readGroup(input: ExtractorInput, seekPosition: PositionHolder): Int {
        val pos = input.position
        if (filled == 0 && pos < dataStart) {
            val gap = dataStart - pos
            if (gap > MAX_SKIP) {
                seekPosition.position = dataStart
                return Extractor.RESULT_SEEK
            }
            input.skipFully(gap.toInt())
            return Extractor.RESULT_CONTINUE
        }
        val rel = pos - filled - dataStart
        if (rel >= groupCount * groupSize) return Extractor.RESULT_END_OF_INPUT
        if (filled == 0 && rel % groupSize != 0L) {
            seekPosition.position = dataStart + rel / groupSize * groupSize
            return Extractor.RESULT_SEEK
        }
        val group = rel / groupSize
        val valid = minOf(blockSize.toLong(), bytesPerChannel - group * blockSize).toInt()
        val n = input.read(groupBuf, filled, groupSize - filled)
        if (n == C.RESULT_END_OF_INPUT) {
            // Truncated file: keep what the last channel's block still has.
            val lastChannelBytes = filled - (channels - 1) * blockSize
            if (lastChannelBytes > 0) emit(group, minOf(valid, lastChannelBytes))
            filled = 0
            return Extractor.RESULT_END_OF_INPUT
        }
        filled += n
        if (filled < groupSize) return Extractor.RESULT_CONTINUE
        emit(group, valid)
        filled = 0
        return Extractor.RESULT_CONTINUE
    }

    private fun emit(group: Long, validBytes: Int) {
        if (validBytes <= 0) return
        val len = DsdBytes.interleaveBlockGroup(groupBuf, blockSize, channels, validBytes, lsbFirst, outBuf)
        val track = trackOutput ?: return
        sample.reset(outBuf, len)
        track.sampleData(sample, len)
        track.sampleMetadata(
            DsdBytes.frameTimeUs(group * blockSize, dsdRate),
            C.BUFFER_FLAG_KEY_FRAME,
            len,
            0,
            null,
        )
    }

    override fun seek(position: Long, timeUs: Long) {
        // Group, timestamp and header state are all derived from the input position.
        filled = 0
    }

    override fun release() = Unit

    private class DsfSeekMap(
        private val dataStart: Long,
        private val groupSize: Long,
        private val blockSize: Int,
        private val groupCount: Long,
        private val dsdRate: Int,
        private val durationUs: Long,
    ) : SeekMap {
        override fun isSeekable() = groupCount > 0
        override fun getDurationUs() = durationUs
        override fun getSeekPoints(timeUs: Long): SeekMap.SeekPoints {
            if (groupCount <= 0) return SeekMap.SeekPoints(SeekPoint(0, dataStart))
            val frame = DsdBytes.timeToFrame(timeUs.coerceAtLeast(0), dsdRate)
            val g = (frame / blockSize).coerceIn(0, groupCount - 1)
            val first = point(g)
            if (first.timeUs >= timeUs || g + 1 >= groupCount) return SeekMap.SeekPoints(first)
            return SeekMap.SeekPoints(first, point(g + 1))
        }

        private fun point(g: Long) =
            SeekPoint(DsdBytes.frameTimeUs(g * blockSize, dsdRate), dataStart + g * groupSize)
    }

    private companion object {
        const val DSD_CHUNK_SIZE = 28L
        const val CHUNK_HEADER = 12
        const val FMT_PAYLOAD_MIN = 40L // through the block size field
        const val MAX_FMT_SIZE = 1024
        const val MAX_SKIP = 1L shl 20
        const val MAX_CHANNELS = 8L
        const val MAX_BLOCK = 1L shl 20
    }
}
