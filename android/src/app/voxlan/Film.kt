package app.voxlan

import android.media.MediaCodec
import android.media.MediaCodecInfo.CodecCapabilities
import android.media.MediaCodecInfo.CodecProfileLevel
import android.media.MediaCodecInfo.EncoderCapabilities
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.Process
import android.os.SystemClock
import android.view.Surface

/** The phone's video chip, which turns whatever is drawn on [canvas] into H.264. Throws if there's none that will. */
class Film(width: Int, height: Int, private val rate: Int, private var bits: Int, private val broken: () -> Unit) {
    private val thread = HandlerThread("voxlan-film", Process.THREAD_PRIORITY_DISPLAY).apply { start() }
    private val codec = MediaCodec.createEncoderByType(KIND)
    val width: Int
    val height: Int
    val canvas: Surface
    /** What a decoder has to see first. Goes in front of every picture that stands alone. */
    private var head = ByteArray(0)
    @Volatile private var closed = false

    init {
        val can = codec.codecInfo.getCapabilitiesForType(KIND)
        val fits = can.videoCapabilities?.isSizeSupported(width, height) != false
        this.width = if (fits) width else (width + 8) / 16 * 16
        this.height = if (fits) height else (height + 8) / 16 * 16
        canvas = try {
            codec.setCallback(events, Handler(thread.looper))
            try {
                set(can, true)
            } catch (e: IllegalStateException) {
                // Picky about something in there. MediaCodec's own errors are of this kind, too.
                codec.reset()
                codec.setCallback(events, Handler(thread.looper))
                set(can, false)
            } catch (e: IllegalArgumentException) {
                codec.reset()
                codec.setCallback(events, Handler(thread.looper))
                set(can, false)
            }
            codec.createInputSurface().also { codec.start() }
        } catch (e: Exception) {
            codec.release()
            thread.quitSafely()
            throw e
        }
    }

    private fun set(can: CodecCapabilities, everything: Boolean) {
        val format = MediaFormat.createVideoFormat(KIND, width, height)
        format.setInteger(MediaFormat.KEY_COLOR_FORMAT, CodecCapabilities.COLOR_FormatSurface)
        format.setInteger(MediaFormat.KEY_BIT_RATE, bits)
        format.setInteger(MediaFormat.KEY_FRAME_RATE, rate)
        format.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 10)
        if (everything) {
            // The simplest kind never holds pictures back.
            format.setInteger(MediaFormat.KEY_PROFILE, CodecProfileLevel.AVCProfileBaseline)
            val much = width * height * rate > 1920 * 1088 * 60
            format.setInteger(MediaFormat.KEY_LEVEL, if (much) CodecProfileLevel.AVCLevel51 else CodecProfileLevel.AVCLevel42)
            format.setInteger(MediaFormat.KEY_PRIORITY, 0)
            format.setInteger(MediaFormat.KEY_OPERATING_RATE, rate)
            format.setInteger(MediaFormat.KEY_LATENCY, 1)
            format.setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709)
            format.setInteger(MediaFormat.KEY_COLOR_RANGE, MediaFormat.COLOR_RANGE_LIMITED)
            format.setInteger(MediaFormat.KEY_COLOR_TRANSFER, MediaFormat.COLOR_TRANSFER_SDR_VIDEO)
            if (Build.VERSION.SDK_INT >= 29) format.setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
            if (can.encoderCapabilities?.isBitrateModeSupported(EncoderCapabilities.BITRATE_MODE_CBR) == true) {
                format.setInteger(MediaFormat.KEY_BITRATE_MODE, EncoderCapabilities.BITRATE_MODE_CBR)
            }
        }
        codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
    }

    /** Before every picture: what the computer would like, see `Asked` in `src/camera/mod.rs`. */
    fun heed(asked: Int) {
        val wish = Bundle()
        if (asked < 0) wish.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
        val b = Math.abs(asked)
        if (b != bits) {
            bits = b
            wish.putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, b)
        }
        if (!wish.isEmpty) codec.setParameters(wish)
    }

    /** After whoever draws has let go of [canvas]. */
    fun close() {
        closed = true
        try {
            codec.stop()
        } catch (e: IllegalStateException) {
            // It broke down before.
        }
        codec.release()
        canvas.release()
        thread.quitSafely()
    }

    private val events get() = object : MediaCodec.Callback() {
        override fun onInputBufferAvailable(c: MediaCodec, index: Int) {}

        override fun onOutputFormatChanged(c: MediaCodec, format: MediaFormat) {}

        override fun onOutputBufferAvailable(c: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
            try {
                val about = info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0
                val key = info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
                val front = if (key && !about) head else ByteArray(0)
                val data = front.copyOf(front.size + info.size)
                c.getOutputBuffer(index)?.run {
                    position(info.offset)
                    get(data, front.size, info.size)
                }
                c.releaseOutputBuffer(index, false)
                if (about) head = data else if (!closed && info.size > 0) Phone.film(data, key, age(info.presentationTimeUs))
            } catch (e: IllegalStateException) {
                // Closed in the middle of it.
            }
        }

        override fun onError(c: MediaCodec, e: MediaCodec.CodecException) {
            if (!closed) broken()
        }
    }

    /** How long ago that was, in microseconds. Cameras use one of two clocks, and don't always say which. */
    private fun age(filmed: Long): Int {
        val now = longArrayOf(SystemClock.elapsedRealtimeNanos(), System.nanoTime())
        return now.map { it / 1000 - filmed }.firstOrNull { it in 0..1_000_000 }?.toInt() ?: 0
    }

    private companion object {
        const val KIND = MediaFormat.MIMETYPE_VIDEO_AVC
    }
}
