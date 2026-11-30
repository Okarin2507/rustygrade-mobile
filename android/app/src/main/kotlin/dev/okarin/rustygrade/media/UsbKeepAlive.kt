package dev.okarin.rustygrade.media

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioTrack
import android.util.Log

/**
 * Inaudible "heartbeat" [AudioTrack] that keeps an actively playing music stream visible to the
 * system while Direct USB plays.
 *
 * In Direct USB mode the audio goes to the DAC through the app's own userspace usbdevfs driver, so
 * AudioFlinger sees no active track (`AudioManager.isMusicActive() == false`). Aggressive OEM power
 * managers (Huawei/Honor PowerGenie, Xiaomi, Oppo/Vivo, Samsung) treat such an app as idle and
 * freeze, kill or throttle it once it is backgrounded with the screen off, even though it runs a
 * media foreground service, and the USB stream drops out. This track gives them the playing music
 * stream they look for.
 *
 * - The signal is a zero-mean +1/0/-1/0 LSB pattern (about -90 dBFS) further scaled by a track gain
 *   of 0.005: far below audibility. The gain is kept non-zero because some OEMs ignore muted tracks.
 * - The track is pinned to the built-in speaker with [AudioTrack.setPreferredDevice], so it never
 *   opens (or competes for) a USB or Bluetooth output.
 * - No audio focus is requested: the real player owns focus.
 *
 * [start] and [stop] are idempotent, thread safe and never throw; failures (e.g. an audio HAL
 * error creating the track) are logged and the keep-alive simply stays off.
 */
class UsbKeepAlive(context: Context) {
    private val audioManager =
        context.applicationContext.getSystemService(Context.AUDIO_SERVICE) as AudioManager

    private val lock = Any()
    private var session: Session? = null

    /** True between a successful [start] and the next [stop]. */
    val isRunning: Boolean
        get() = synchronized(lock) { session != null }

    /** Starts the heartbeat if it is not running already. Never throws. */
    fun start() {
        synchronized(lock) {
            if (session != null) return
            session = try {
                createSession()
            } catch (t: Throwable) {
                Log.w(TAG, "Keep-alive track unavailable", t)
                null
            }
            if (session != null) Log.i(TAG, "Keep-alive started")
        }
    }

    /** Stops the heartbeat and releases the track if it is running. Never throws. */
    fun stop() {
        val s = synchronized(lock) { session.also { session = null } } ?: return
        s.stopped = true
        try {
            s.track.pause()
            s.track.flush()
        } catch (t: Throwable) {
            Log.w(TAG, "Keep-alive pause failed", t)
        }
        try {
            s.thread.join(JOIN_TIMEOUT_MS)
            if (s.thread.isAlive) Log.w(TAG, "Keep-alive writer did not exit in ${JOIN_TIMEOUT_MS} ms")
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        }
        try {
            s.track.stop()
        } catch (t: Throwable) {
            Log.w(TAG, "Keep-alive stop failed", t)
        }
        try {
            s.track.release()
        } catch (t: Throwable) {
            Log.w(TAG, "Keep-alive release failed", t)
        }
        Log.i(TAG, "Keep-alive stopped")
    }

    private fun createSession(): Session? {
        val minBytes = AudioTrack.getMinBufferSize(
            SAMPLE_RATE, AudioFormat.CHANNEL_OUT_MONO, AudioFormat.ENCODING_PCM_16BIT,
        )
        if (minBytes <= 0) {
            Log.w(TAG, "getMinBufferSize failed ($minBytes): keep-alive disabled")
            return null
        }
        val track = AudioTrack.Builder()
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_MEDIA)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                    .build(),
            )
            .setAudioFormat(
                AudioFormat.Builder()
                    .setSampleRate(SAMPLE_RATE)
                    .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                    .build(),
            )
            .setTransferMode(AudioTrack.MODE_STREAM)
            .setBufferSizeInBytes(maxOf(minBytes * 2, CHUNK.size * 2))
            .build()
        try {
            if (track.state != AudioTrack.STATE_INITIALIZED) {
                Log.w(TAG, "Keep-alive track not initialized (state=${track.state})")
                track.release()
                return null
            }
            val speaker = audioManager.getDevices(AudioManager.GET_DEVICES_OUTPUTS)
                .firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER }
            if (speaker == null || !track.setPreferredDevice(speaker)) {
                Log.w(TAG, "Could not pin keep-alive track to the built-in speaker")
            }
            track.setVolume(TRACK_GAIN)
            track.play()
        } catch (t: Throwable) {
            try { track.release() } catch (_: Throwable) {}
            throw t
        }
        val s = Session(track)
        s.thread = Thread({ writeLoop(s) }, THREAD_NAME).apply { isDaemon = true }
        try {
            s.thread.start()
        } catch (t: Throwable) {
            try { track.release() } catch (_: Throwable) {}
            throw t
        }
        return s
    }

    private fun writeLoop(s: Session) {
        try {
            while (!s.stopped) {
                val n = s.track.write(CHUNK, 0, CHUNK.size, AudioTrack.WRITE_BLOCKING)
                when {
                    n < 0 -> {
                        if (!s.stopped) Log.w(TAG, "Keep-alive write failed ($n): writer exits")
                        return
                    }
                    // Paused (stopping) or briefly stalled: avoid a busy spin.
                    n == 0 -> Thread.sleep(IDLE_SLEEP_MS)
                }
            }
        } catch (_: InterruptedException) {
        } catch (t: Throwable) {
            if (!s.stopped) Log.w(TAG, "Keep-alive writer crashed", t)
        }
    }

    private class Session(val track: AudioTrack) {
        lateinit var thread: Thread

        @Volatile var stopped = false
    }

    private companion object {
        const val TAG = "RustyKeepAlive"
        const val THREAD_NAME = "rustygrade-keepalive"
        const val SAMPLE_RATE = 48_000
        const val TRACK_GAIN = 0.005f
        const val JOIN_TIMEOUT_MS = 400L
        const val IDLE_SLEEP_MS = 20L

        /** ~100 ms of +1, 0, -1, 0 (zero mean, ±1 LSB). Shared, read-only. */
        val CHUNK = ShortArray(SAMPLE_RATE / 10) { i ->
            when (i and 3) {
                0 -> 1
                2 -> -1
                else -> 0
            }.toShort()
        }
    }
}
