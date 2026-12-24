package app.voxlan

import android.graphics.ImageFormat
import android.graphics.Rect
import android.graphics.SurfaceTexture
import android.graphics.YuvImage
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.Process
import android.view.Surface
import java.io.ByteArrayOutputStream
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.Callable
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicInteger

/** Modular camera frame encoder interface. Belongs to the camera thread except control hooks. */
interface VideoEncoder {
    val film: SurfaceTexture
    fun onFrame(width: Int, height: Int, screen: Int, front: Boolean, timestampNs: Long)
    fun requestKeyFrame() {}
    fun setBitrate(bps: Int) {}
    fun close()

    companion object {
        const val CODEC_MJPEG = 0
        const val CODEC_H264 = 1
        const val FLAG_KEYFRAME = 1
    }
}

/**
 * Hardware H.264 encoder using Android `MediaCodec` + zero-copy GL `Surface` input.
 * Recreates the encoder transparently if the phone rotates (swapping width/height) without
 * interrupting the Camera2 session.
 */
class H264Encoder(private val rate: Int, initialBitrateBps: Int) : VideoEncoder {
    private val gl = GlRenderer()
    override val film: SurfaceTexture get() = gl.film

    private val targetBitrate = AtomicInteger(initialBitrateBps.coerceIn(250_000, 35_000_000))
    @Volatile private var codec: MediaCodec? = null
    private var inputSurface: Surface? = null
    private var drainThread: Thread? = null
    @Volatile private var draining = false
    @Volatile private var closed = false
    private var curWidth = 0
    private var curHeight = 0

    init {
        // Verify an AVC encoder exists up front so Camera can fall back cleanly to MJPEG if not.
        MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC).release()
    }

    override fun onFrame(width: Int, height: Int, screen: Int, front: Boolean, timestampNs: Long) {
        if (closed) return
        val w = (width and 1.inv()).coerceAtLeast(16)
        val h = (height and 1.inv()).coerceAtLeast(16)
        if (codec == null || curWidth != w || curHeight != h) {
            configure(w, h)
        }
        gl.draw(w, h, screen, front, timestampNs)
    }

    override fun requestKeyFrame() {
        val c = codec ?: return
        try {
            c.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) })
        } catch (_: Exception) {
        }
    }

    override fun setBitrate(bps: Int) {
        val clamped = bps.coerceIn(250_000, 35_000_000)
        targetBitrate.set(clamped)
        val c = codec ?: return
        try {
            c.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, clamped) })
        } catch (_: Exception) {
        }
    }

    private fun configure(w: Int, h: Int) {
        stopCodec()
        val bps = targetBitrate.get()
        val enc = openCodec(w, h, bps)
        val surface = enc.createInputSurface()
        gl.attachOutput(surface)
        enc.start()

        curWidth = w
        curHeight = h
        inputSurface = surface
        codec = enc
        draining = true
        drainThread = Thread({ drainLoop(enc, w, h) }, "voxlan-h264-out").apply {
            isDaemon = true
            start()
        }
    }

    private fun openCodec(w: Int, h: Int, bps: Int): MediaCodec {
        // Try low-latency tuned format first, then fall back to plain baseline format for quirky OEMs.
        val attempts = listOf(true, false)
        var lastErr: Exception? = null
        for (tuned in attempts) {
            var enc: MediaCodec? = null
            try {
                enc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
                val fmt = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
                    setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                    setInteger(MediaFormat.KEY_BIT_RATE, bps)
                    setInteger(MediaFormat.KEY_FRAME_RATE, rate)
                    setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
                    setInteger(MediaFormat.KEY_PRIORITY, 0)
                    if (tuned) {
                        setInteger(MediaFormat.KEY_OPERATING_RATE, rate)
                        setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR)
                        if (Build.VERSION.SDK_INT >= 30) {
                            setInteger(MediaFormat.KEY_LATENCY, 1)
                            setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                        }
                    }
                }
                enc.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                return enc
            } catch (e: Exception) {
                lastErr = e
                try { enc?.release() } catch (_: Exception) {}
            }
        }
        throw lastErr ?: IllegalStateException("No H.264 encoder available")
    }

    private fun drainLoop(enc: MediaCodec, width: Int, height: Int) {
        Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
        val info = MediaCodec.BufferInfo()
        var csd = ByteArray(0)
        var outBuf = ByteArray(256 * 1024)
        while (draining && !closed) {
            val idx = try {
                enc.dequeueOutputBuffer(info, 10_000)
            } catch (_: Exception) {
                break
            }
            if (idx < 0) continue
            try {
                val buf = enc.getOutputBuffer(idx)
                val size = info.size
                if (buf != null && size > 0) {
                    buf.position(info.offset)
                    buf.limit(info.offset + size)
                    val isConfig = (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                    if (isConfig) {
                        csd = ByteArray(size)
                        buf.get(csd)
                    } else {
                        val keyframe = (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0
                        val needPrefix = keyframe && csd.isNotEmpty() && !startsWithSps(buf, info.offset, size)
                        val total = size + if (needPrefix) csd.size else 0
                        if (outBuf.size < total) {
                            outBuf = ByteArray(total + 64 * 1024)
                        }
                        var pos = 0
                        if (needPrefix) {
                            System.arraycopy(csd, 0, outBuf, 0, csd.size)
                            pos = csd.size
                        }
                        buf.get(outBuf, pos, size)
                        val flags = if (keyframe) VideoEncoder.FLAG_KEYFRAME else 0
                        Phone.frame(VideoEncoder.CODEC_H264, flags, info.presentationTimeUs, width, height, outBuf, total)
                    }
                }
            } finally {
                try { enc.releaseOutputBuffer(idx, false) } catch (_: Exception) {}
            }
        }
    }

    private fun startsWithSps(buf: java.nio.ByteBuffer, offset: Int, size: Int): Boolean {
        if (size < 5) return false
        val b0 = buf.get(offset).toInt()
        val b1 = buf.get(offset + 1).toInt()
        val b2 = buf.get(offset + 2).toInt()
        val b3 = buf.get(offset + 3).toInt()
        val nal = when {
            b0 == 0 && b1 == 0 && b2 == 0 && b3 == 1 -> buf.get(offset + 4).toInt() and 0x1F
            b0 == 0 && b1 == 0 && b2 == 1 -> b3 and 0x1F
            else -> 0
        }
        return nal == 7
    }

    private fun stopCodec() {
        draining = false
        gl.detachOutput()
        val c = codec
        codec = null
        try { c?.signalEndOfInputStream() } catch (_: Exception) {}
        try { drainThread?.join(200) } catch (_: Exception) {}
        drainThread = null
        try { c?.stop() } catch (_: Exception) {}
        try { c?.release() } catch (_: Exception) {}
        try { inputSurface?.release() } catch (_: Exception) {}
        inputSurface = null
    }

    override fun close() {
        closed = true
        stopCodec()
        gl.close()
    }
}

/** Legacy MJPEG fallback encoder using GPU NV21 shrinking + parallel `YuvImage` JPEG compression. */
class MjpegEncoder(private val width: Int, private val height: Int, private val quality: Int) : VideoEncoder {
    private val shrinker = Shrinker(width)
    override val film: SurfaceTexture get() = shrinker.film

    private class Slot(size: Int) {
        val picture = ByteArray(size)
        val jpeg = ByteArrayOutputStream(128 * 1024)
    }

    private val idle = ArrayBlockingQueue<Slot>(SQUEEZERS + 1).apply {
        repeat(SQUEEZERS + 1) { add(Slot(width * height * 3 / 2)) }
    }
    private val squeezers = Executors.newFixedThreadPool(SQUEEZERS)
    private val mail = Executors.newSingleThreadExecutor()

    override fun onFrame(width: Int, height: Int, screen: Int, front: Boolean, timestampNs: Long) {
        val slot = idle.poll() ?: return
        shrinker.shrink(width, height, screen, front, slot.picture)
        val ptsUs = timestampNs / 1000L
        val job = squeezers.submit(Callable {
            try {
                slot.jpeg.reset()
                YuvImage(slot.picture, ImageFormat.NV21, width, height, null)
                    .compressToJpeg(Rect(0, 0, width, height), quality, slot.jpeg)
                slot.jpeg.toByteArray()
            } finally {
                idle.add(slot)
            }
        })
        mail.execute {
            val bytes = job.get()
            Phone.frame(VideoEncoder.CODEC_MJPEG, VideoEncoder.FLAG_KEYFRAME, ptsUs, width, height, bytes, bytes.size)
        }
    }

    override fun close() {
        shrinker.close()
        squeezers.shutdown()
        mail.shutdown()
    }

    private companion object {
        const val SQUEEZERS = 3
    }
}
