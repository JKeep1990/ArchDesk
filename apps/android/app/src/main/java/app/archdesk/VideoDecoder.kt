package app.archdesk

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.util.Log
import android.view.Surface

/**
 * H.264 Annex-B access units from the session -> hardware MediaCodec ->
 * Surface. Low-latency mode on Android 11+ when the decoder supports it;
 * frames are rendered as soon as they leave the decoder (no clock).
 *
 * `feed` runs on the Rust viewer thread, the output drain on its own thread.
 * Decoder delay = time from queueInputBuffer to the output buffer (the
 * presentation timestamp carries the monotonic queue time).
 */
class VideoDecoder(
    private val onStats: (DecoderStats) -> Unit,
    /** The stream cannot go on without a new keyframe (called with the lock held: must not block). */
    private val onNeedKey: () -> Unit,
) {
    data class DecoderStats(
        val name: String,
        val lowLatency: Boolean,
        val avgMs: Double,
        val maxMs: Double,
        val frames: Long,
        val dropped: Long,
    )

    private val lock = Object()
    @Volatile private var codec: MediaCodec? = null
    private var surface: Surface? = null
    private var width = 0
    private var height = 0
    private var drain: Thread? = null
    private var needKey = true

    /** The codec failed (a decoder error, the media service restarted): only a new one helps. */
    @Volatile private var broken = false

    /** Earliest next restart of a broken codec (`System.nanoTime`). */
    private var retryAt = System.nanoTime()
    private var name = ""
    private var lowLatency = false

    /** Replayed when the decoder (re)starts. */
    private val gop = GopBuffer(MAX_GOP_FRAMES, MAX_GOP_BYTES)

    /** This session has sent video already (a restart then needs a keyframe). */
    private var streaming = false

    private var frames = 0L
    private var dropped = 0L
    private var sumUs = 0L
    private var maxUs = 0L
    private var n = 0
    private var lastReport = System.nanoTime()

    fun setSurface(s: Surface?) = synchronized(lock) {
        surface = s
        restart()
    }

    fun configure(w: Int, h: Int) = synchronized(lock) {
        if (w == width && h == height && codec != null) return
        width = w
        height = h
        restart()
    }

    fun feed(data: ByteArray, key: Boolean) = synchronized(lock) {
        streaming = true
        gop.add(data, key)
        if (broken) {
            val now = System.nanoTime()
            if (now - retryAt >= 0) {
                retryAt = now + RETRY_NS
                Log.w(TAG, "decoder failed: starting a new one")
                restart() // replays the run, this frame included
            } else {
                dropped++
            }
            return
        }
        val c = codec ?: return
        if (needKey && !key) {
            dropped++
            return
        }
        needKey = !queue(c, data, key)
        // Without this the picture would stay frozen: hosts send keyframes only on demand.
        if (needKey) onNeedKey()
    }

    /** A new session: forget the old stream (no replay of its GOP). */
    fun reset() = synchronized(lock) {
        stop()
        gop.clear()
        streaming = false
        width = 0
        height = 0
    }

    fun release() = synchronized(lock) {
        stop()
        surface = null
    }

    private fun queue(c: MediaCodec, data: ByteArray, key: Boolean): Boolean {
        return try {
            val idx = c.dequeueInputBuffer(INPUT_WAIT_US)
            if (idx < 0) {
                dropped++
                return false
            }
            val buf = c.getInputBuffer(idx) ?: return false
            if (data.size > buf.capacity()) {
                c.queueInputBuffer(idx, 0, 0, 0, 0)
                dropped++
                return false
            }
            buf.clear()
            buf.put(data)
            val flags = if (key) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
            c.queueInputBuffer(idx, 0, data.size, System.nanoTime() / 1000, flags)
            true
        } catch (e: IllegalStateException) {
            Log.w(TAG, "decoder input", e)
            broken = true
            false
        }
    }

    private fun restart() {
        stop()
        broken = false
        val s = surface ?: return
        if (width <= 0 || height <= 0 || !s.isValid) return
        val fmt = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height)
        fmt.setInteger(MediaFormat.KEY_PRIORITY, 0) // realtime
        fmt.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, maxOf(width * height, 1 shl 20))
        val codecName = MediaCodecList(MediaCodecList.REGULAR_CODECS).findDecoderForFormat(fmt)
        val c = try {
            if (codecName != null) MediaCodec.createByCodecName(codecName)
            else MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        } catch (e: Exception) {
            Log.e(TAG, "no H.264 decoder", e)
            broken = true
            return
        }
        name = c.name
        lowLatency = false
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val caps = c.codecInfo.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC)
            if (caps.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)) {
                fmt.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                lowLatency = true
            }
        }
        try {
            c.configure(fmt, s, null, 0)
            c.start()
        } catch (e: Exception) {
            Log.e(TAG, "decoder start failed", e)
            c.release()
            broken = true
            return
        }
        codec = c
        Log.i(TAG, "decoder $name ${width}x$height lowLatency=$lowLatency")
        val t = Thread({ drainLoop(c) }, "video-out")
        drain = t
        t.start()
        needKey = true
        // Replay the frames since the last keyframe so the picture appears at
        // once; without a complete run ask for a new keyframe.
        for ((i, f) in gop.frames().withIndex()) {
            needKey = !queue(c, f, i == 0)
            if (needKey) break
        }
        if (needKey && streaming) onNeedKey()
    }

    private fun stop() {
        val c = codec ?: return
        codec = null
        try {
            c.stop()
        } catch (_: Exception) {
        }
        drain?.join(500)
        drain = null
        c.release()
    }

    private fun drainLoop(c: MediaCodec) {
        val info = MediaCodec.BufferInfo()
        while (true) {
            val idx = try {
                c.dequeueOutputBuffer(info, OUTPUT_WAIT_US)
            } catch (e: IllegalStateException) {
                // Not our own `stop`: `feed` starts a new codec.
                if (codec === c) broken = true
                return
            }
            if (idx < 0) {
                if (codec !== c) return
                continue
            }
            val us = System.nanoTime() / 1000 - info.presentationTimeUs
            try {
                c.releaseOutputBuffer(idx, true)
            } catch (e: IllegalStateException) {
                if (codec === c) broken = true
                return
            }
            frames++
            n++
            sumUs += us
            if (us > maxUs) maxUs = us
            val now = System.nanoTime()
            if (now - lastReport >= 1_000_000_000L) {
                onStats(
                    DecoderStats(name, lowLatency, sumUs / 1000.0 / n, maxUs / 1000.0, frames, dropped),
                )
                Log.i(TAG, "decoder delay avg %.1f ms max %.1f ms (%d frames)".format(sumUs / 1000.0 / n, maxUs / 1000.0, n))
                n = 0
                sumUs = 0
                maxUs = 0
                lastReport = now
            }
        }
    }

    private companion object {
        const val TAG = "ArchDesk"
        const val INPUT_WAIT_US = 20_000L
        const val OUTPUT_WAIT_US = 10_000L
        const val RETRY_NS = 1_000_000_000L
        const val MAX_GOP_FRAMES = 30
        const val MAX_GOP_BYTES = 4 shl 20
    }
}
